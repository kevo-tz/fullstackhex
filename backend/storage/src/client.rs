//! S3-compatible storage client with SigV4 signing.
//!
//! Provides upload (streaming), download (streaming), delete,
//! list objects, presigned URLs, and multipart upload.

use domain::error::ApiError;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};

// Object keys and multipart upload IDs are percent-encoded with the RFC 3986
// unreserved set (upload IDs are opaque and may contain `+`, `/` or `=`). That is
// what SigV4 expects in the canonical path and query string; `url::Url::parse`
// keeps existing `%XX` escapes unchanged.

/// Build the URL of an object. `/` separates the key's segments; everything
/// else outside the unreserved set is escaped, so that `?` and `#` in a key
/// cannot end the path.
fn build_object_url(endpoint: &str, bucket: &str, key: &str) -> Result<url::Url, url::ParseError> {
    let path = key
        .split('/')
        .map(|segment| urlencoding::encode(segment))
        .collect::<Vec<_>>()
        .join("/");
    let endpoint = endpoint.trim_end_matches('/');
    url::Url::parse(&format!("{endpoint}/{bucket}/{path}"))
}

/// The error for a failed read of `key`: only a 404 means that it is missing.
async fn read_error(key: &str, resp: reqwest::Response) -> ApiError {
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return ApiError::NotFound(format!("Object not found: {key}"));
    }
    let body = resp.text().await.unwrap_or_default();
    ApiError::ServiceUnavailable(format!("Download failed: HTTP {status}: {body}"))
}

/// Information about an object in the bucket.
#[derive(Debug, Clone, Serialize)]
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
    pub last_modified: String,
}

/// Upload a file to the storage bucket with buffered body.
/// Prefer [`upload_streaming`] for large payloads.
pub async fn upload(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
    body: Vec<u8>,
    content_type: &str,
) -> Result<(), ApiError> {
    let url = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = url.to_string();
    let signed = sign_request(config, "PUT", &url_str, content_type, &body)?;
    let req = client
        .put(url.as_str())
        .body(body)
        .header("Content-Type", content_type)
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", &signed.payload_hash)
        .header("Authorization", &signed.authorization);
    let resp = req
        .send()
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Upload failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(ApiError::ServiceUnavailable(format!(
            "Upload failed: HTTP {}",
            resp.status()
        )));
    }
    Ok(())
}

/// How long storage may neither take nor send data before a request fails.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// A streaming upload body of known length.
///
/// reqwest's own `read_timeout` runs from the moment the request is sent until
/// the answer arrives, so it would cut off every slow upload. This body notes
/// each chunk that is taken, and [`UploadBody::send`] gives up only when
/// nothing has moved for the idle timeout.
pub struct UploadBody {
    length: u64,
    body: reqwest::Body,
    moved: tokio::sync::watch::Receiver<()>,
    idle_timeout: Duration,
}

impl UploadBody {
    /// `length` must be the exact size of `stream`: S3 answers 411 without one.
    pub fn new<S, E>(length: u64, stream: S) -> Self
    where
        S: futures_util::Stream<Item = Result<bytes::Bytes, E>> + Send + 'static,
        E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
    {
        use futures_util::StreamExt;
        let (tx, moved) = tokio::sync::watch::channel(());
        // The sender lives in the stream, which reqwest drops at its end.
        let stream = stream.inspect(move |_| {
            tx.send_replace(());
        });
        Self {
            length,
            body: reqwest::Body::wrap_stream(stream),
            moved,
            idle_timeout: IDLE_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Send `req` with this body; the error says why it was not accepted.
    async fn send(self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
        let Self {
            length,
            body,
            mut moved,
            idle_timeout,
        } = self;
        let response = req.header("Content-Length", length).body(body).send();
        let stalled = async {
            loop {
                match tokio::time::timeout(idle_timeout, moved.changed()).await {
                    Ok(Ok(())) => {}
                    // All sent: the answer gets the same time.
                    Ok(Err(_)) => return tokio::time::sleep(idle_timeout).await,
                    Err(_) => return,
                }
            }
        };
        let response = tokio::select! {
            response = response => response.map_err(|e| e.to_string())?,
            () = stalled => return Err(format!("no progress for {idle_timeout:?}")),
        };
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let reason = tokio::time::timeout(idle_timeout, response.text()).await;
        let reason = reason.ok().and_then(Result::ok).unwrap_or_default();
        Err(format!("HTTP {status}: {reason}"))
    }
}

/// The body of a download, failing when storage sends nothing for `idle_timeout`.
///
/// Only time spent waiting for storage counts. reqwest's `read_timeout` also
/// counts the time until the next chunk is asked for, so it cuts off a client
/// that reads slowly.
pub fn body_stream(
    response: reqwest::Response,
    idle_timeout: Duration,
) -> impl futures_util::Stream<Item = std::io::Result<bytes::Bytes>> + Send + 'static {
    use futures_util::StreamExt;
    use std::future::Future;
    use std::task::{Poll, ready};

    let mut body = Box::pin(response.bytes_stream());
    // Runs from the first time that storage had nothing until it has something.
    let mut silence = None;
    futures_util::stream::poll_fn(move |cx| match body.poll_next_unpin(cx) {
        Poll::Ready(chunk) => {
            silence = None;
            Poll::Ready(chunk.map(|c| c.map_err(std::io::Error::other)))
        }
        Poll::Pending => {
            let timer = silence.get_or_insert_with(|| Box::pin(tokio::time::sleep(idle_timeout)));
            ready!(timer.as_mut().poll(cx));
            Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("storage sent nothing for {idle_timeout:?}"),
            ))))
        }
    })
}

/// Upload a file to the storage bucket with a streaming body.
/// Uses `UNSIGNED-PAYLOAD` to avoid buffering the entire payload for SigV4.
/// `client` must not have a read or total timeout, see [`UploadBody`].
pub async fn upload_streaming(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
    content_type: &str,
    body: UploadBody,
) -> Result<(), ApiError> {
    let url = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = url.to_string();
    let signed = sign_request_unsigned(config, "PUT", &url_str, content_type)?;
    let req = client
        .put(url.as_str())
        .header("Content-Type", content_type)
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", "UNSIGNED-PAYLOAD")
        .header("Authorization", &signed.authorization);
    body.send(req)
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Upload failed: {e}")))?;
    Ok(())
}

/// Download a file from the storage bucket into memory.
/// Prefer [`download_streaming`] for large objects.
pub async fn download(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
) -> Result<Vec<u8>, ApiError> {
    let url = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = url.to_string();
    let signed = sign_request(config, "GET", &url_str, "", &[])?;
    let req = client
        .get(url.as_str())
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", &signed.payload_hash)
        .header("Authorization", &signed.authorization);
    let resp = req
        .send()
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Download failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(read_error(key, resp).await);
    }
    // Guard against unbounded download sizes (100 MB limit)
    const MAX_DOWNLOAD_SIZE: usize = 100 * 1024 * 1024;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| ApiError::InternalError(format!("Failed to read response: {e}")))?;
    if bytes.len() > MAX_DOWNLOAD_SIZE {
        return Err(ApiError::InternalError(
            "Download exceeds maximum size (100 MB)".to_string(),
        ));
    }
    Ok(bytes.to_vec())
}

/// Download a file from the storage bucket, returning a streaming response.
/// Read its body through [`body_stream`], and give `client` no read timeout.
pub async fn download_streaming(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
) -> Result<reqwest::Response, ApiError> {
    let url = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = url.to_string();
    let signed = sign_request_unsigned(config, "GET", &url_str, "")?;
    let request = client
        .get(url.as_str())
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", "UNSIGNED-PAYLOAD")
        .header("Authorization", &signed.authorization)
        .send();
    let unavailable = |e: String| ApiError::ServiceUnavailable(format!("Download failed: {e}"));
    let silent = |_| unavailable(format!("no answer for {IDLE_TIMEOUT:?}"));
    let resp = tokio::time::timeout(IDLE_TIMEOUT, request)
        .await
        .map_err(silent)?
        .map_err(|e| unavailable(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(tokio::time::timeout(IDLE_TIMEOUT, read_error(key, resp))
            .await
            .unwrap_or_else(silent));
    }
    // Guard against unbounded downloads: reject streaming downloads
    // larger than 500MB to prevent proxy memory exhaustion.
    if let Some(len) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        && len > 500 * 1024 * 1024
    {
        return Err(ApiError::ValidationError(format!(
            "Object too large for streaming download: {key} ({len} bytes, max 500MB)"
        )));
    }
    Ok(resp)
}

/// Delete a file from the storage bucket.
pub async fn delete(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
) -> Result<(), ApiError> {
    let url = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = url.to_string();
    let signed = sign_request(config, "DELETE", &url_str, "", &[])?;
    let req = client
        .delete(url.as_str())
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", &signed.payload_hash)
        .header("Authorization", &signed.authorization);
    let resp = req
        .send()
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Delete failed: {e}")))?;
    if !resp.status().is_success() && resp.status() != 204 {
        return Err(ApiError::ServiceUnavailable(format!(
            "Delete failed: HTTP {}",
            resp.status()
        )));
    }
    Ok(())
}

/// Pages of 1000 objects that [`list`] fetches before it gives up.
const MAX_LIST_PAGES: usize = 100;

/// List all objects whose key starts with `prefix`.
pub async fn list(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    prefix: &str,
) -> Result<Vec<ObjectInfo>, ApiError> {
    let base = build_object_url(&config.endpoint, &config.bucket, "")
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let mut objects = Vec::new();
    let mut continuation: Option<String> = None;
    for _ in 0..MAX_LIST_PAGES {
        // SigV4 wants the parameters sorted by name.
        let mut query = String::new();
        if let Some(token) = &continuation {
            query = format!("continuation-token={}&", urlencoding::encode(token));
        }
        let url_str = format!(
            "{base}?{query}list-type=2&prefix={}",
            urlencoding::encode(prefix)
        );
        let signed = sign_request(config, "GET", &url_str, "", &[])?;
        let resp = client
            .get(&url_str)
            .header("Host", &signed.host)
            .header("X-Amz-Date", &signed.amz_date)
            .header("X-Amz-Content-Sha256", &signed.payload_hash)
            .header("Authorization", &signed.authorization)
            .send()
            .await
            .map_err(|e| ApiError::ServiceUnavailable(format!("List failed: {e}")))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| ApiError::ServiceUnavailable(format!("List failed: {e}")))?;
        if !status.is_success() {
            return Err(ApiError::ServiceUnavailable(format!(
                "List failed: HTTP {status}: {body}"
            )));
        }

        continuation = parse_list_page(&body, &mut objects)?;
        if continuation.is_none() {
            return Ok(objects);
        }
    }
    Err(ApiError::ServiceUnavailable(format!(
        "List failed: more than {MAX_LIST_PAGES} pages; use a longer prefix"
    )))
}

/// Add one `ListObjectsV2` response to `objects`; returns the token of the next
/// page, if there is one.
fn parse_list_page(xml: &str, objects: &mut Vec<ObjectInfo>) -> Result<Option<String>, ApiError> {
    use quick_xml::events::Event;
    let bad_xml = |e: String| ApiError::ServiceUnavailable(format!("List failed: bad XML: {e}"));
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut truncated = false;
    let mut next_token = None;
    loop {
        let start = match reader.read_event().map_err(|e| bad_xml(e.to_string()))? {
            Event::Start(start) => start,
            Event::Eof => break,
            _ => continue,
        };
        let name = start.name();
        let field = name.as_ref().to_string();
        if field == "Contents" {
            objects.push(ObjectInfo {
                key: String::new(),
                size: 0,
                last_modified: String::new(),
            });
            continue;
        }
        if !matches!(
            field.as_str(),
            "Key" | "Size" | "LastModified" | "IsTruncated" | "NextContinuationToken"
        ) {
            continue;
        }
        let raw = reader
            .read_text(name)
            .map_err(|e| bad_xml(e.to_string()))?
            .into_inner();
        let text = quick_xml::escape::unescape(&raw)
            .map_err(|e| bad_xml(e.to_string()))?
            .into_owned();
        match (field.as_str(), objects.last_mut()) {
            ("IsTruncated", _) => truncated = text == "true",
            ("NextContinuationToken", _) => next_token = Some(text),
            ("Key", Some(object)) => object.key = text,
            ("Size", Some(object)) => object.size = text.parse().unwrap_or(0),
            ("LastModified", Some(object)) => object.last_modified = text,
            _ => {}
        }
    }
    Ok(next_token.filter(|_| truncated))
}

/// Longest lifetime SigV4 allows for a presigned URL: 7 days.
pub const MAX_PRESIGN_EXPIRY: Duration = Duration::from_secs(604_800);

/// Generate an AWS SigV4 presigned URL scoped to a specific method and expiry.
///
/// The returned URL includes signed query parameters (X-Amz-Algorithm,
/// X-Amz-Credential, X-Amz-Date, X-Amz-Expires, X-Amz-SignedHeaders,
/// X-Amz-Signature) that restrict the HTTP method and time window.
pub fn presigned_url(
    config: &super::StorageConfig,
    key: &str,
    method: &str,
    expiry: Duration,
) -> Result<String, ApiError> {
    let url = build_object_url(&config.public_endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;

    // The signature covers the Host header, which carries a non-default port.
    let mut host = url.host_str().unwrap_or("localhost").to_string();
    if let Some(port) = url.port() {
        host = format!("{host}:{port}");
    }
    let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = amz_date[..8].to_string();
    let expires = expiry.as_secs();

    let algorithm = "AWS4-HMAC-SHA256";
    let credential_scope = format!("{}/{}/{}/aws4_request", date_stamp, config.region, "s3");
    let credential = format!("{}/{}", config.access_key, credential_scope);

    // Canonical query string (sorted alphabetically, Signature appended at the end)
    let mut query_params = [
        ("X-Amz-Algorithm", algorithm.to_string()),
        (
            "X-Amz-Credential",
            urlencoding::encode(&credential).into_owned(),
        ),
        ("X-Amz-Date", amz_date.clone()),
        ("X-Amz-Expires", expires.to_string()),
        ("X-Amz-SignedHeaders", "host".to_string()),
    ];
    query_params.sort_by(|a, b| a.0.cmp(b.0));

    let canonical_query_string = query_params
        .iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("&");

    // Canonical request
    let canonical_headers = format!("host:{}\n", host.to_lowercase());
    let signed_headers = "host";
    let payload_hash = "UNSIGNED-PAYLOAD";

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method,
        url.path(),
        canonical_query_string,
        canonical_headers,
        signed_headers,
        payload_hash
    );

    // String to sign
    let string_to_sign = format!(
        "{}\n{}\n{}\n{}",
        algorithm,
        amz_date,
        credential_scope,
        sha256_hex(canonical_request.as_bytes())
    );

    // Derive signing key
    let k_date = hmac_sha256(format!("AWS4{}", config.secret_key).as_bytes(), &date_stamp)?;
    let k_region = hmac_sha256(&k_date, &config.region)?;
    let k_service = hmac_sha256(&k_region, "s3")?;
    let k_signing = hmac_sha256(&k_service, "aws4_request")?;
    let signature = hex(&hmac_sha256(&k_signing, &string_to_sign)?);

    Ok(format!(
        "{}?{}&X-Amz-Signature={}",
        url, canonical_query_string, signature
    ))
}

// ── Multipart upload ──────────────────────────────────────────────────────

/// Result from initiating a multipart upload.
#[derive(Debug, Clone, Serialize)]
pub struct MultipartUpload {
    pub upload_id: String,
    pub key: String,
}

/// Part info returned from `upload_part`.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct PartInfo {
    pub part_number: u32,
    pub etag: String,
}

/// Initiate a multipart upload. Returns the upload ID.
pub async fn create_multipart_upload(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
    content_type: &str,
) -> Result<MultipartUpload, ApiError> {
    let url = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = format!("{}?uploads", url);
    let signed = sign_request_unsigned(config, "POST", &url_str, content_type)?;

    let mut req = client
        .post(&url_str)
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", "UNSIGNED-PAYLOAD")
        .header("Authorization", &signed.authorization);
    if !content_type.is_empty() {
        req = req.header("Content-Type", content_type);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Multipart init failed: {e}")))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(ApiError::ServiceUnavailable(format!(
            "Multipart init failed: HTTP {status}: {body}"
        )));
    }

    // Parse XML for UploadId
    let body = resp
        .text()
        .await
        .map_err(|e| ApiError::InternalError(format!("Failed to read init response: {e}")))?;
    use quick_xml::Reader;
    use quick_xml::events::Event;
    let mut reader = Reader::from_str(&body);
    let mut upload_id = None;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) if e.name().as_ref() == "UploadId" => {
                upload_id = Some(
                    reader
                        .read_text(e.name())
                        .map_err(|e| {
                            ApiError::InternalError(format!("Failed to read UploadId text: {e}"))
                        })?
                        .into_inner()
                        .into_owned(),
                );
            }
            Ok(Event::Eof) => break,
            Ok(Event::Start(ref e)) if e.name().as_ref() == "Key" => {
                // Read key text but don't store — just consume it
                let _ = reader.read_text(e.name());
            }
            Err(e) => {
                return Err(ApiError::InternalError(format!(
                    "XML parse error: {e} body={body}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }
    let upload_id = upload_id
        .ok_or_else(|| ApiError::InternalError(format!("Missing UploadId in response: {body}")))?
        .to_string();

    Ok(MultipartUpload {
        upload_id,
        key: key.to_string(),
    })
}

/// Upload a single part of a multipart upload. Returns the ETag.
pub async fn upload_part(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
    upload_id: &str,
    part_number: u32,
    body: Vec<u8>,
) -> Result<PartInfo, ApiError> {
    let base = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = format!(
        "{}?partNumber={}&uploadId={}",
        base,
        part_number,
        urlencoding::encode(upload_id)
    );
    let signed = sign_request(config, "PUT", &url_str, "", &body)?;

    let resp = client
        .put(&url_str)
        .body(body)
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", &signed.payload_hash)
        .header("Authorization", &signed.authorization)
        .send()
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Part upload failed: {e}")))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(ApiError::ServiceUnavailable(format!(
            "Part upload failed: HTTP {status}: {body}"
        )));
    }

    let etag = resp
        .headers()
        .get("ETag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim_matches('"')
        .to_string();

    Ok(PartInfo { part_number, etag })
}

/// Upload a single part of a multipart upload with a streaming body.
///
/// Uses `UNSIGNED-PAYLOAD` so the full part isn't buffered for SigV4 hashing.
/// Prefer this over [`upload_part`] for large parts; part size is set by the
/// client and only the final part may be smaller than 5 MB. `client` must not
/// have a read or total timeout, see [`UploadBody`].
pub async fn upload_part_streaming(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
    upload_id: &str,
    part_number: u32,
    body: UploadBody,
) -> Result<PartInfo, ApiError> {
    let base = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = format!(
        "{}?partNumber={}&uploadId={}",
        base,
        part_number,
        urlencoding::encode(upload_id)
    );
    let signed = sign_request_unsigned(config, "PUT", &url_str, "")?;

    let req = client
        .put(&url_str)
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", "UNSIGNED-PAYLOAD")
        .header("Authorization", &signed.authorization);
    let resp = body
        .send(req)
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Part upload failed: {e}")))?;

    let etag = resp
        .headers()
        .get("ETag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim_matches('"')
        .to_string();

    Ok(PartInfo { part_number, etag })
}

/// Build the XML body for completing a multipart upload. S3 requires the parts
/// in ascending order.
fn build_complete_multipart_xml(parts: &[PartInfo]) -> String {
    use quick_xml::escape::escape;
    let mut parts: Vec<&PartInfo> = parts.iter().collect();
    parts.sort_by_key(|p| p.part_number);
    let mut xml =
        String::from("<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">");
    for p in parts {
        let safe_etag = escape(&p.etag);
        xml.push_str(&format!(
            "<Part><PartNumber>{}</PartNumber><ETag>\"{}\"</ETag></Part>",
            p.part_number, safe_etag
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}

/// How long storage may take to assemble the parts of a multipart upload.
const COMPLETE_TIMEOUT: Duration = Duration::from_secs(600);

/// Complete a multipart upload by providing all parts with their ETags.
/// Give `client` no read timeout: storage may be silent while it assembles them.
pub async fn complete_multipart_upload(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
    upload_id: &str,
    parts: &[PartInfo],
) -> Result<(), ApiError> {
    let base = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = format!("{}?uploadId={}", base, urlencoding::encode(upload_id));

    let xml = build_complete_multipart_xml(parts);

    let signed = sign_request(config, "POST", &url_str, "application/xml", xml.as_bytes())?;

    let resp = client
        .post(&url_str)
        .timeout(COMPLETE_TIMEOUT)
        .body(xml)
        .header("Content-Type", "application/xml")
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", &signed.payload_hash)
        .header("Authorization", &signed.authorization)
        .send()
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Multipart complete failed: {e}")))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(ApiError::ServiceUnavailable(format!(
            "Multipart complete failed: HTTP {status}: {body}"
        )));
    }

    // Assembling can take long, so S3 may send the 200 before it knows the
    // outcome; a failure is then an <Error> document in the body.
    let body = resp
        .text()
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Multipart complete failed: {e}")))?;
    if body.contains("<Error>") {
        return Err(ApiError::ServiceUnavailable(format!(
            "Multipart complete failed: {body}"
        )));
    }

    Ok(())
}

/// Abort a multipart upload, cleaning up any uploaded parts.
pub async fn abort_multipart_upload(
    client: &reqwest::Client,
    config: &super::StorageConfig,
    key: &str,
    upload_id: &str,
) -> Result<(), ApiError> {
    let base = build_object_url(&config.endpoint, &config.bucket, key)
        .map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let url_str = format!("{}?uploadId={}", base, urlencoding::encode(upload_id));
    let signed = sign_request_unsigned(config, "DELETE", &url_str, "")?;

    let resp = client
        .delete(&url_str)
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", "UNSIGNED-PAYLOAD")
        .header("Authorization", &signed.authorization)
        .send()
        .await
        .map_err(|e| ApiError::ServiceUnavailable(format!("Multipart abort failed: {e}")))?;

    let status = resp.status();
    if !status.is_success() && status != 204 {
        let body = resp.text().await.unwrap_or_default();
        return Err(ApiError::ServiceUnavailable(format!(
            "Multipart abort failed: HTTP {status}: {body}"
        )));
    }

    Ok(())
}

/// Signed request components.
pub struct SignedRequest {
    pub host: String,
    pub amz_date: String,
    pub payload_hash: String,
    pub authorization: String,
}

/// Sign a request with AWS SigV4 using `UNSIGNED-PAYLOAD` as the content hash.
/// Use for streaming requests where the full body hash is not known ahead of time.
pub fn sign_request_unsigned(
    config: &super::StorageConfig,
    method: &str,
    url: &str,
    content_type: &str,
) -> Result<SignedRequest, ApiError> {
    sign_request_inner(
        config,
        method,
        url,
        content_type,
        "UNSIGNED-PAYLOAD".to_string(),
    )
}

/// Sign a request with AWS SigV4.
pub fn sign_request(
    config: &super::StorageConfig,
    method: &str,
    url: &str,
    content_type: &str,
    body: &[u8],
) -> Result<SignedRequest, ApiError> {
    sign_request_inner(config, method, url, content_type, sha256_hex(body))
}

fn sign_request_inner(
    config: &super::StorageConfig,
    method: &str,
    url: &str,
    content_type: &str,
    payload_hash: String,
) -> Result<SignedRequest, ApiError> {
    let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = amz_date[..8].to_string();

    let parsed =
        url::Url::parse(url).map_err(|e| ApiError::InternalError(format!("Invalid URL: {e}")))?;
    let host = parsed.host_str().unwrap_or("localhost").to_string();
    let uri = parsed.path();
    let query = canonical_query(parsed.query().unwrap_or(""));

    let mut headers = vec![
        ("host".to_string(), host.clone()),
        ("x-amz-content-sha256".to_string(), payload_hash.clone()),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    if !content_type.is_empty() {
        headers.push(("content-type".to_string(), content_type.to_string()));
    }

    // Build canonical headers (sorted by key name)
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_headers = headers
        .iter()
        .map(|(k, v)| format!("{}:{}", k.to_lowercase(), v.trim()))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.to_lowercase())
        .collect::<Vec<_>>()
        .join(";");

    // Canonical request
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method, uri, query, canonical_headers, signed_headers, payload_hash
    );

    // String to sign
    let algorithm = "AWS4-HMAC-SHA256";
    let credential_scope = format!("{}/{}/{}/aws4_request", date_stamp, config.region, "s3");
    let string_to_sign = format!(
        "{}\n{}\n{}\n{}",
        algorithm,
        amz_date,
        credential_scope,
        sha256_hex(canonical_request.as_bytes())
    );

    // Signing key
    let k_date = hmac_sha256(format!("AWS4{}", config.secret_key).as_bytes(), &date_stamp)?;
    let k_region = hmac_sha256(&k_date, &config.region)?;
    let k_service = hmac_sha256(&k_region, "s3")?;
    let k_signing = hmac_sha256(&k_service, "aws4_request")?;

    // Signature
    let signature = hex(&hmac_sha256(&k_signing, &string_to_sign)?);

    let authorization = format!(
        "{} Credential={}/{}, SignedHeaders={}, Signature={}",
        algorithm, config.access_key, credential_scope, signed_headers, signature
    );

    Ok(SignedRequest {
        host,
        amz_date,
        payload_hash,
        authorization,
    })
}

/// The SigV4 canonical form of an already encoded query string: sorted, and with
/// `=` after a parameter that has no value (`?uploads`).
fn canonical_query(query: &str) -> String {
    let mut params: Vec<String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.contains('=') {
            true => p.to_string(),
            false => format!("{p}="),
        })
        .collect();
    params.sort_unstable();
    params.join("&")
}

/// Compute SHA256 hash of a byte slice, returned as hex.
fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Compute HMAC-SHA256.
fn hmac_sha256(key: &[u8], data: &str) -> Result<Vec<u8>, domain::error::ApiError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key)
        .map_err(|e| domain::error::ApiError::InternalError(format!("HMAC key error: {e}")))?;
    mac.update(data.as_bytes());
    Ok(mac.finalize().into_bytes().to_vec())
}

/// Convert bytes to hex string.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn sha256_matches() {
        assert_eq!(
            sha256_hex(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn hmac_sha256_produces_output() {
        let result = hmac_sha256(b"secret", "data").unwrap();
        assert_eq!(result.len(), 32);
    }

    #[test]
    fn hex_encodes_bytes() {
        assert_eq!(hex(&[0xab, 0xcd]), "abcd");
    }

    #[test]
    fn sign_request_includes_required_fields() {
        let config = crate::StorageConfig {
            endpoint: "http://localhost:9000".to_string(),
            public_endpoint: "http://pub.local:9000".to_string(),
            access_key: "dummy_access_key".to_string(),
            secret_key: "dummy_secret_key".to_string(),
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        };
        let signed = sign_request(
            &config,
            "GET",
            "http://localhost:9000/test-bucket/file.txt",
            "",
            &[],
        )
        .unwrap();
        assert!(!signed.authorization.is_empty());
        assert!(!signed.amz_date.is_empty());
        assert!(!signed.payload_hash.is_empty());
        assert_eq!(signed.host, "localhost");
    }

    #[test]
    fn presigned_url_uses_public_endpoint() {
        let config = crate::StorageConfig {
            endpoint: "http://localhost:9000".to_string(),
            public_endpoint: "http://pub.local:9000".to_string(),
            access_key: "dummy_access_key".to_string(),
            secret_key: "dummy_secret_key".to_string(),
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        };
        let url = presigned_url(
            &config,
            "file.txt",
            "GET",
            std::time::Duration::from_secs(3600),
        )
        .unwrap();
        assert!(
            url.starts_with("http://pub.local:9000/test-bucket/file.txt?"),
            "should have query params: {url}"
        );
        assert!(
            url.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"),
            "should contain SigV4 algorithm: {url}"
        );
        assert!(
            url.contains("X-Amz-Signature="),
            "should contain signature: {url}"
        );
        assert!(
            url.contains("X-Amz-Expires=3600"),
            "should contain expiry: {url}"
        );
    }

    #[test]
    fn sign_request_with_content_type_includes_header() {
        let config = crate::StorageConfig {
            endpoint: "http://localhost:9000".to_string(),
            public_endpoint: "http://pub.local:9000".to_string(),
            access_key: "dummy_access_key".to_string(),
            secret_key: "dummy_secret_key".to_string(),
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        };
        let signed = sign_request(
            &config,
            "PUT",
            "http://localhost:9000/test-bucket/file.txt",
            "application/json",
            b"{}",
        )
        .unwrap();
        assert!(signed.authorization.contains("AWS4-HMAC-SHA256"));
        assert!(signed.authorization.contains("dummy_access_key"));
        assert_eq!(signed.host, "localhost");
        assert!(!signed.payload_hash.is_empty());
    }

    #[test]
    fn sign_request_empty_body_produces_valid_hash() {
        let config = crate::StorageConfig {
            endpoint: "http://localhost:9000".to_string(),
            public_endpoint: "http://pub.local:9000".to_string(),
            access_key: "dummy_access_key".to_string(),
            secret_key: "dummy_secret_key".to_string(),
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        };
        let signed = sign_request(
            &config,
            "GET",
            "http://localhost:9000/test-bucket/file.txt",
            "",
            &[],
        )
        .unwrap();
        // SHA-256 of empty body
        assert_eq!(
            signed.payload_hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sha256_empty_body() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn hmac_sha256_with_empty_data() {
        let result = hmac_sha256(b"secret", "").unwrap();
        assert_eq!(result.len(), 32);
    }

    #[test]
    fn hex_zero_bytes() {
        assert_eq!(hex(&[0x00, 0x01, 0xff]), "0001ff");
    }

    #[test]
    fn canonical_query_sorts_and_completes_parameters() {
        assert_eq!(canonical_query(""), "");
        assert_eq!(canonical_query("uploads"), "uploads=");
        assert_eq!(
            canonical_query("uploadId=x%2B&partNumber=2"),
            "partNumber=2&uploadId=x%2B"
        );
    }

    // ── build_object_url tests ──────────────────────────────────────────

    #[test]
    fn build_object_url_regular_key() {
        let url = build_object_url("http://localhost:9000", "bucket", "file.txt").unwrap();
        assert_eq!(url.to_string(), "http://localhost:9000/bucket/file.txt");
    }

    #[test]
    fn build_object_url_empty_key_gets_trailing_slash() {
        let url = build_object_url("http://localhost:9000", "bucket", "").unwrap();
        assert_eq!(url.to_string(), "http://localhost:9000/bucket/");
    }

    #[test]
    fn build_object_url_nested_key() {
        let url = build_object_url("http://localhost:9000", "bucket", "a/b/c.txt").unwrap();
        assert_eq!(url.to_string(), "http://localhost:9000/bucket/a/b/c.txt");
    }

    #[test]
    fn build_object_url_invalid_endpoint_fails() {
        let result = build_object_url("not a valid url", "bucket", "key");
        assert!(result.is_err());
    }

    #[test]
    fn build_object_url_trailing_slash_on_endpoint() {
        let url = build_object_url("http://localhost:9000/", "bucket", "file.txt").unwrap();
        assert_eq!(url.to_string(), "http://localhost:9000/bucket/file.txt");
    }

    #[test]
    fn build_object_url_escapes_everything_but_slashes() {
        let url = build_object_url("http://localhost:9000", "bucket", "a b/c?d#e+f%41").unwrap();
        assert_eq!(url.path(), "/bucket/a%20b/c%3Fd%23e%2Bf%2541");
        assert_eq!((url.query(), url.fragment()), (None, None));
    }

    // ── List tests ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn list_follows_every_page() {
        use wiremock::matchers::{method, query_param, query_param_is_missing};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = server.uri();
        let page = |key: &str, tail: &str| {
            let xml = format!(
                "<ListBucketResult><Contents><Key>{key}</Key><Size>42</Size>\
                 <LastModified>2026-01-02T03:04:05.000Z</LastModified></Contents>{tail}\
                 </ListBucketResult>"
            );
            ResponseTemplate::new(200).set_body_raw(xml, "application/xml")
        };
        Mock::given(method("GET"))
            .and(query_param("prefix", "a b"))
            .and(query_param_is_missing("continuation-token"))
            .respond_with(page(
                "a b &amp; c",
                "<IsTruncated>true</IsTruncated><NextContinuationToken>t+/=</NextContinuationToken>",
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("continuation-token", "t+/="))
            .respond_with(page("second", "<IsTruncated>false</IsTruncated>"))
            .expect(1)
            .mount(&server)
            .await;

        let objects = list(&reqwest::Client::new(), &config, "a b").await.unwrap();
        let keys: Vec<_> = objects.iter().map(|o| o.key.as_str()).collect();
        assert_eq!(keys, ["a b & c", "second"]);
        assert_eq!(objects[0].size, 42);
        assert_eq!(objects[0].last_modified, "2026-01-02T03:04:05.000Z");
    }

    /// Answer every request with `status` and `body`.
    async fn always(status: u16, body: &str) -> (wiremock::MockServer, crate::StorageConfig) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_string(body))
            .mount(&server)
            .await;
        let mut config = test_config();
        config.endpoint = server.uri();
        (server, config)
    }

    #[tokio::test]
    async fn storage_failures_are_not_reported_as_missing_or_empty() {
        let (_server, config) = always(403, "<Error><Code>AccessDenied</Code></Error>").await;
        let client = reqwest::Client::new();
        let unavailable = |e: ApiError| matches!(e, ApiError::ServiceUnavailable(_));
        assert!(unavailable(list(&client, &config, "").await.unwrap_err()));
        assert!(unavailable(
            download_streaming(&client, &config, "k").await.unwrap_err()
        ));

        let (_server, config) = always(404, "").await;
        assert!(matches!(
            download_streaming(&client, &config, "k").await,
            Err(ApiError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn complete_notices_an_error_sent_with_status_200() {
        let (_server, config) = always(200, "<Error><Code>InternalError</Code></Error>").await;
        let client = reqwest::Client::new();
        let result = complete_multipart_upload(&client, &config, "k", "id", &[]).await;
        assert!(matches!(result, Err(ApiError::ServiceUnavailable(_))));
    }

    // ── Multipart XML body tests ────────────────────────────────────────

    #[test]
    fn complete_multipart_xml_single_part() {
        let parts = [PartInfo {
            part_number: 1,
            etag: "abc123".to_string(),
        }];
        let xml = build_complete_multipart_xml(&parts);
        assert!(xml.contains("<PartNumber>1</PartNumber>"));
        assert!(xml.contains("<ETag>\"abc123\"</ETag>"));
        assert!(xml.starts_with("<CompleteMultipartUpload"));
        assert!(xml.ends_with("</CompleteMultipartUpload>"));
    }

    #[test]
    fn complete_multipart_xml_multiple_parts() {
        let parts = [
            PartInfo {
                part_number: 1,
                etag: "etag1".to_string(),
            },
            PartInfo {
                part_number: 2,
                etag: "etag2".to_string(),
            },
        ];
        let xml = build_complete_multipart_xml(&parts);
        assert!(xml.contains("<PartNumber>1</PartNumber>"));
        assert!(xml.contains("<PartNumber>2</PartNumber>"));
        assert!(xml.contains("<ETag>\"etag1\"</ETag>"));
        assert!(xml.contains("<ETag>\"etag2\"</ETag>"));
    }

    #[test]
    fn complete_multipart_xml_empty_parts() {
        let parts: [PartInfo; 0] = [];
        let xml = build_complete_multipart_xml(&parts);
        assert!(xml.starts_with("<CompleteMultipartUpload"));
        assert!(xml.ends_with("</CompleteMultipartUpload>"));
        // No <Part> elements when empty
        assert!(!xml.contains("<Part>"));
    }

    // ── Multipart integration tests (wiremock) ───────────────────────────

    fn test_config() -> crate::StorageConfig {
        crate::StorageConfig {
            endpoint: "http://localhost:0".to_string(),
            public_endpoint: "http://pub.local:9000".to_string(),
            access_key: "dummy_access_key".to_string(),
            secret_key: "dummy_secret_key".to_string(),
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        }
    }

    #[tokio::test]
    async fn multipart_init_round_trip() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        let init_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<InitiateMultipartUploadResult>
  <Bucket>test-bucket</Bucket>
  <Key>big-file.dat</Key>
  <UploadId>upload-id-123</UploadId>
</InitiateMultipartUploadResult>"#;

        Mock::given(method("POST"))
            .and(path("/test-bucket/big-file.dat"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(init_xml, "application/xml"))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            create_multipart_upload(&client, &config, "big-file.dat", "application/octet-stream")
                .await;

        assert!(result.is_ok(), "init failed: {:?}", result.err());
        let multipart = result.unwrap();
        assert_eq!(multipart.upload_id, "upload-id-123");
        assert_eq!(multipart.key, "big-file.dat");
    }

    #[tokio::test]
    async fn multipart_init_failure_on_error_status() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("POST"))
            .and(path("/test-bucket/big-file.dat"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_string("<Error><Code>AccessDenied</Code></Error>"),
            )
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = create_multipart_upload(&client, &config, "big-file.dat", "").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn multipart_upload_two_parts_and_complete() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        // Mount the complete mock FIRST so it takes priority over init for matching
        let complete_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CompleteMultipartUploadResult>
  <Bucket>test-bucket</Bucket>
  <Key>big-file.dat</Key>
  <ETag>&quot;final-etag-123&quot;</ETag>
</CompleteMultipartUploadResult>"#;

        Mock::given(method("POST"))
            .and(path("/test-bucket/big-file.dat"))
            .and(query_param("uploadId", "uid-456"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(complete_xml, "application/xml"))
            .expect(1)
            .mount(&mock_server)
            .await;

        let init_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<InitiateMultipartUploadResult>
  <Bucket>test-bucket</Bucket>
  <Key>big-file.dat</Key>
  <UploadId>uid-456</UploadId>
</InitiateMultipartUploadResult>"#;

        Mock::given(method("POST"))
            .and(path("/test-bucket/big-file.dat"))
            .and(query_param("uploads", ""))
            .respond_with(ResponseTemplate::new(200).set_body_raw(init_xml, "application/xml"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let multipart =
            create_multipart_upload(&client, &config, "big-file.dat", "application/octet-stream")
                .await
                .expect("init failed");
        assert_eq!(multipart.upload_id, "uid-456");

        // Upload part 1
        Mock::given(method("PUT"))
            .and(path("/test-bucket/big-file.dat"))
            .and(query_param("partNumber", "1"))
            .and(query_param("uploadId", "uid-456"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"etag-part-1\""))
            .expect(1)
            .mount(&mock_server)
            .await;

        let part1 = upload_part(
            &client,
            &config,
            "big-file.dat",
            "uid-456",
            1,
            b"part one data".to_vec(),
        )
        .await
        .expect("part 1 failed");
        assert_eq!(part1.part_number, 1);
        assert_eq!(part1.etag, "etag-part-1");

        // Upload part 2
        Mock::given(method("PUT"))
            .and(path("/test-bucket/big-file.dat"))
            .and(query_param("partNumber", "2"))
            .and(query_param("uploadId", "uid-456"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"etag-part-2\""))
            .expect(1)
            .mount(&mock_server)
            .await;

        let part2 = upload_part(
            &client,
            &config,
            "big-file.dat",
            "uid-456",
            2,
            b"part two data".to_vec(),
        )
        .await
        .expect("part 2 failed");
        assert_eq!(part2.part_number, 2);
        assert_eq!(part2.etag, "etag-part-2");

        // Complete the multipart upload
        let result =
            complete_multipart_upload(&client, &config, "big-file.dat", "uid-456", &[part1, part2])
                .await;
        assert!(result.is_ok(), "complete failed: {:?}", result.err());
    }

    #[tokio::test]
    async fn multipart_upload_part_streaming_success() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("PUT"))
            .and(path("/test-bucket/big-file.dat"))
            .and(query_param("partNumber", "1"))
            .and(query_param("uploadId", "uid-stream"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"etag-streamed-1\""))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let body = chunks(&["streamed ", "part data"]);
        let part = upload_part_streaming(&client, &config, "big-file.dat", "uid-stream", 1, body)
            .await
            .expect("streamed part upload failed");

        assert_eq!(part.part_number, 1);
        assert_eq!(part.etag, "etag-streamed-1");
    }

    #[tokio::test]
    async fn multipart_upload_part_streaming_surfaces_error_status() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("PUT"))
            .and(path("/test-bucket/big-file.dat"))
            .and(query_param("partNumber", "1"))
            .and(query_param("uploadId", "uid-stream-err"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_string("<Error><Code>AccessDenied</Code></Error>"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let body = chunks(&["streamed ", "part data"]);
        let result =
            upload_part_streaming(&client, &config, "big-file.dat", "uid-stream-err", 1, body)
                .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn multipart_abort_mid_upload() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        let init_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<InitiateMultipartUploadResult>
  <Bucket>test-bucket</Bucket>
  <Key>big-file.dat</Key>
  <UploadId>uid-abort-789</UploadId>
</InitiateMultipartUploadResult>"#;

        Mock::given(method("POST"))
            .and(path("/test-bucket/big-file.dat"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(init_xml, "application/xml"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let multipart =
            create_multipart_upload(&client, &config, "big-file.dat", "application/octet-stream")
                .await
                .expect("init failed");
        assert_eq!(multipart.upload_id, "uid-abort-789");

        // Upload part 1
        Mock::given(method("PUT"))
            .and(path("/test-bucket/big-file.dat"))
            .and(query_param("partNumber", "1"))
            .and(query_param("uploadId", "uid-abort-789"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"etag-abort-1\""))
            .mount(&mock_server)
            .await;

        let _part1 = upload_part(
            &client,
            &config,
            "big-file.dat",
            "uid-abort-789",
            1,
            b"data".to_vec(),
        )
        .await
        .expect("part 1 failed");

        // Abort before completing
        Mock::given(method("DELETE"))
            .and(path("/test-bucket/big-file.dat"))
            .and(query_param("uploadId", "uid-abort-789"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&mock_server)
            .await;

        let result =
            abort_multipart_upload(&client, &config, "big-file.dat", "uid-abort-789").await;
        assert!(result.is_ok(), "abort failed: {:?}", result.err());
    }

    #[tokio::test]
    async fn multipart_abort_nonexistent_upload() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("DELETE"))
            .and(path("/test-bucket/big-file.dat"))
            .and(query_param("uploadId", "no-such-upload"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            abort_multipart_upload(&client, &config, "big-file.dat", "no-such-upload").await;
        assert!(result.is_err());
    }

    // ── Upload / Download / Delete / List integration tests ──────────────

    #[tokio::test]
    async fn upload_success() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("PUT"))
            .and(path("/test-bucket/file.txt"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = upload(
            &client,
            &config,
            "file.txt",
            b"hello".to_vec(),
            "text/plain",
        )
        .await;
        assert!(result.is_ok(), "upload failed: {:?}", result.err());
    }

    #[tokio::test]
    async fn upload_fails_on_404() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("PUT"))
            .and(path("/test-bucket/missing.txt"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = upload(
            &client,
            &config,
            "missing.txt",
            b"data".to_vec(),
            "text/plain",
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn download_success() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("GET"))
            .and(path("/test-bucket/file.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_string("file content"))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = download(&client, &config, "file.txt").await;
        assert!(result.is_ok(), "download failed: {:?}", result.err());
        assert_eq!(result.unwrap(), b"file content");
    }

    #[tokio::test]
    async fn download_fails_on_404() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("GET"))
            .and(path("/test-bucket/nope.txt"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = download(&client, &config, "nope.txt").await;
        assert!(result.is_err());
    }

    fn chunks(parts: &'static [&'static str]) -> UploadBody {
        let length = parts.iter().map(|p| p.len() as u64).sum();
        let parts = parts
            .iter()
            .map(|p| Ok::<_, std::io::Error>(bytes::Bytes::from_static(p.as_bytes())));
        UploadBody::new(length, futures_util::stream::iter(parts))
    }

    /// `count` chunks of one byte, each after `pause`.
    fn slow(count: u64, pause: Duration) -> UploadBody {
        let stream = futures_util::stream::unfold(0, move |sent| async move {
            if sent == count {
                return None;
            }
            tokio::time::sleep(pause).await;
            let chunk = Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"x"));
            Some((chunk, sent + 1))
        });
        UploadBody::new(count, stream).idle_timeout(Duration::from_millis(500))
    }

    #[tokio::test]
    async fn only_a_stalled_upload_times_out() {
        let (_server, config) = always(200, "").await;
        let client = reqwest::Client::new();

        // Takes twice the idle timeout, but keeps moving.
        let steady = slow(10, Duration::from_millis(100));
        let result = upload_streaming(&client, &config, "k", "text/plain", steady).await;
        assert!(result.is_ok(), "{result:?}");
        let steady = slow(10, Duration::from_millis(100));
        let result = upload_part_streaming(&client, &config, "k", "id", 1, steady).await;
        assert!(result.is_ok(), "{result:?}");

        let stalled = slow(2, Duration::from_secs(60));
        let result = upload_streaming(&client, &config, "k", "text/plain", stalled).await;
        assert!(
            matches!(&result, Err(ApiError::ServiceUnavailable(e)) if e.contains("no progress")),
            "{result:?}"
        );
    }

    /// Serves one download: 4 MB announced, `sent` bytes of it sent, then silence.
    pub(crate) async fn serve_4mb(sent: usize) -> crate::StorageConfig {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0; 4096]).await;
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", 4 << 20);
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&vec![b'x'; sent]).await.unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        config
    }

    #[tokio::test]
    async fn a_client_that_reads_slowly_gets_the_whole_download() {
        use futures_util::StreamExt;
        let config = serve_4mb(4 << 20).await;
        let resp = download_streaming(&reqwest::Client::new(), &config, "k").await;
        let mut body = Box::pin(body_stream(resp.unwrap(), Duration::from_millis(300)));
        let mut got = body.next().await.unwrap().unwrap().len();
        // Longer than the idle timeout, but it is the client that waits.
        tokio::time::sleep(Duration::from_millis(900)).await;
        while let Some(chunk) = body.next().await {
            got += chunk.unwrap().len();
        }
        assert_eq!(got, 4 << 20);
    }

    #[tokio::test]
    async fn a_download_that_stalls_times_out() {
        use futures_util::StreamExt;
        let config = serve_4mb(1000).await;
        let resp = download_streaming(&reqwest::Client::new(), &config, "k").await;
        let body = body_stream(resp.unwrap(), Duration::from_millis(300));
        let chunks =
            tokio::time::timeout(Duration::from_secs(10), body.take(100).collect::<Vec<_>>());
        let first_error = chunks.await.unwrap().into_iter().find_map(Result::err);
        assert_eq!(first_error.unwrap().kind(), std::io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn an_upload_that_gets_no_answer_times_out() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
            .mount(&server)
            .await;
        let mut config = test_config();
        config.endpoint = server.uri();
        let body = chunks(&["all of it"]).idle_timeout(Duration::from_millis(300));
        let client = reqwest::Client::new();
        let result = upload_streaming(&client, &config, "k", "text/plain", body).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn upload_streaming_success() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("PUT"))
            .and(path("/test-bucket/stream.dat"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let body = chunks(&["streaming data"]);
        let result = upload_streaming(
            &client,
            &config,
            "stream.dat",
            "application/octet-stream",
            body,
        )
        .await;
        assert!(
            result.is_ok(),
            "streaming upload failed: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn download_streaming_success() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("GET"))
            .and(path("/test-bucket/stream-out.dat"))
            .respond_with(ResponseTemplate::new(200).set_body_string("stream data"))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = download_streaming(&client, &config, "stream-out.dat").await;
        assert!(
            result.is_ok(),
            "streaming download failed: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn delete_success() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("DELETE"))
            .and(path("/test-bucket/to-delete.txt"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = delete(&client, &config, "to-delete.txt").await;
        assert!(result.is_ok(), "delete failed: {:?}", result.err());
    }

    #[tokio::test]
    async fn delete_accepts_200_as_success() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        Mock::given(method("DELETE"))
            .and(path("/test-bucket/to-delete.txt"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = delete(&client, &config, "to-delete.txt").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn list_with_prefix() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        let list_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Contents><Key>prefix/file1.txt</Key></Contents>
  <Contents><Key>prefix/file2.txt</Key></Contents>
</ListBucketResult>"#;

        Mock::given(method("GET"))
            .and(path("/test-bucket/"))
            .and(query_param("list-type", "2"))
            .and(query_param("prefix", "prefix/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(list_xml, "application/xml"))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = list(&client, &config, "prefix/").await;
        assert!(result.is_ok(), "list failed: {:?}", result.err());
        let objects = result.unwrap();
        assert_eq!(objects.len(), 2);
        assert_eq!(objects[0].key, "prefix/file1.txt");
        assert_eq!(objects[1].key, "prefix/file2.txt");
    }

    #[tokio::test]
    async fn list_empty_prefix() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        let mut config = test_config();
        config.endpoint = mock_server.uri();

        let empty_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
</ListBucketResult>"#;

        Mock::given(method("GET"))
            .and(path("/test-bucket/"))
            .and(query_param("list-type", "2"))
            .and(query_param("prefix", ""))
            .respond_with(ResponseTemplate::new(200).set_body_raw(empty_xml, "application/xml"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = list(&client, &config, "").await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn upload_id_is_percent_encoded_in_signed_query() {
        let config = crate::StorageConfig {
            endpoint: "http://localhost:9000".to_string(),
            public_endpoint: "http://localhost:9000".to_string(),
            access_key: "k".to_string(),
            secret_key: "s".to_string(),
            bucket: "b".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        };
        let id = "a+b/c=";
        let url = format!(
            "http://localhost:9000/b/users/u/x?uploadId={}",
            urlencoding::encode(id)
        );
        assert!(url.ends_with("uploadId=a%2Bb%2Fc%3D"));
        let parsed = url::Url::parse(&url).unwrap();
        assert_eq!(parsed.query(), Some("uploadId=a%2Bb%2Fc%3D"));
        let pairs: Vec<_> = parsed.query_pairs().collect();
        assert_eq!(pairs[0].1, id);
        assert!(sign_request(&config, "DELETE", &url, "", b"").is_ok());
    }
}
