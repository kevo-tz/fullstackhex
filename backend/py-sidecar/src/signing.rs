//! HMAC-SHA256 request signing shared with the Python sidecar.
//!
//! The signature covers the caller identity *and* the request itself
//! (method, request-target, timestamp, nonce), so a captured header set cannot
//! be replayed against another endpoint or with a fresh nonce. The payload is
//! compact JSON with sorted keys and raw UTF-8; py-api (`app/main.py`,
//! `_validate_hmac`) rebuilds it byte for byte.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::SidecarError;

/// The user a sidecar request is made on behalf of.
#[derive(Debug, Clone, Copy)]
pub struct SidecarIdentity<'a> {
    pub user_id: &'a str,
    pub email: &'a str,
    pub name: &'a str,
}

/// Fields bound into one signature.
#[derive(Debug, Clone, Copy)]
pub struct SignedFields<'a> {
    pub method: &'a str,
    /// Request-target exactly as sent (path plus any `?query`).
    pub path: &'a str,
    pub identity: SidecarIdentity<'a>,
    pub timestamp: u64,
    pub nonce: &'a str,
}

fn payload(f: &SignedFields<'_>) -> String {
    // serde_json::json! uses a sorted map, giving the canonical key order.
    serde_json::json!({
        "email": f.identity.email,
        "method": f.method,
        "name": f.identity.name,
        "nonce": f.nonce,
        "path": f.path,
        "timestamp": f.timestamp,
        "user_id": f.identity.user_id,
    })
    .to_string()
}

/// Compute the hex HMAC-SHA256 signature. Errors when `secret` is empty.
pub fn sign(secret: &str, fields: &SignedFields<'_>) -> Result<String, SidecarError> {
    if secret.is_empty() {
        return Err(SidecarError::InvalidInput(
            "SIDECAR_SHARED_SECRET is empty".into(),
        ));
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .map_err(|e| SidecarError::InvalidInput(format!("HMAC init failed: {e}")))?;
    mac.update(payload(fields).as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Verify a signature in constant time.
pub fn verify(secret: &str, fields: &SignedFields<'_>, signature: &str) -> bool {
    let Ok(expected) = sign(secret, fields) else {
        return false;
    };
    let (a, b) = (expected.as_bytes(), signature.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields<'a>(path: &'a str, name: &'a str, nonce: &'a str) -> SignedFields<'a> {
        SignedFields {
            method: "GET",
            path,
            identity: SidecarIdentity {
                user_id: "u-1",
                email: "jose@example.com",
                name,
            },
            timestamp: 1_712_345_678,
            nonce,
        }
    }

    /// Shared cross-stack vector; py-api's
    /// `test_hmac_utf8_name_matches_rust_signature` uses the same values.
    #[test]
    fn cross_stack_vector() {
        let sig = sign(
            "vector-secret",
            &fields("/notes?limit=5", "José Ñandú 测试", "n-1"),
        )
        .unwrap();
        assert_eq!(sig, VECTOR_SIG);
    }

    pub(crate) const VECTOR_SIG: &str =
        "932625e904c59fe975bbc730464d3186bbf952033e735484fe1d9e8b6d1180b0"; // pragma: allowlist secret

    #[test]
    fn roundtrip_and_binding() {
        let f = fields("/a", "N", "n-1");
        let sig = sign("s", &f).unwrap();
        assert!(verify("s", &f, &sig));
        assert!(!verify("other", &f, &sig));
        assert!(
            !verify("s", &fields("/b", "N", "n-1"), &sig),
            "path is bound"
        );
        assert!(
            !verify("s", &fields("/a", "N", "n-2"), &sig),
            "nonce is bound"
        );
        let mut post = f;
        post.method = "POST";
        assert!(!verify("s", &post, &sig), "method is bound");
    }

    #[test]
    fn empty_secret_is_an_error() {
        assert!(sign("", &fields("/a", "N", "n")).is_err());
    }
}
