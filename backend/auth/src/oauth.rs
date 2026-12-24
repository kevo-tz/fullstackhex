//! OAuth2 provider integration (Google, GitHub).

use domain::error::ApiError;
use oauth2::basic::{
    BasicClient, BasicErrorResponse, BasicRevocationErrorResponse, BasicTokenIntrospectionResponse,
    BasicTokenResponse,
};
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet, EndpointSet,
    RedirectUrl, StandardRevocableToken, TokenResponse, TokenUrl,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Longest wait for one call to an OAuth provider.
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);

type ConfiguredClient = oauth2::Client<
    BasicErrorResponse,
    BasicTokenResponse,
    BasicTokenIntrospectionResponse,
    StandardRevocableToken,
    BasicRevocationErrorResponse,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointSet,
>;

/// The callback URL registered with a provider.
///
/// `base` (`OAUTH_REDIRECT_URL`) is the common part, e.g.
/// `http://localhost:8001/auth/oauth`; `/{provider}/callback` is appended.
/// A base that already names the callback path is used as it is.
pub fn callback_url(base: &str, provider: &OAuthProvider) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/callback") {
        return base.to_string();
    }
    format!("{base}/{provider}/callback")
}

/// Supported OAuth providers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OAuthProvider {
    Google,
    GitHub,
}

impl std::fmt::Display for OAuthProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OAuthProvider::Google => write!(f, "google"),
            OAuthProvider::GitHub => write!(f, "github"),
        }
    }
}

/// User info returned from an OAuth provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthUserInfo {
    pub provider: OAuthProvider,
    pub provider_id: String,
    pub email: String,
    pub name: Option<String>,
}

/// OAuth service for handling provider flows.
pub struct OAuthService {
    google_client: Option<ConfiguredClient>,
    github_client: Option<ConfiguredClient>,
    http_client: reqwest::Client,
    /// Dedicated client for token exchange (no redirects), reused across calls.
    token_exchange_client: oauth2::reqwest::Client,
}

impl OAuthService {
    /// Create a new OAuth service from auth config fields.
    pub fn new(
        google_client_id: Option<String>,
        google_client_secret: Option<String>,
        github_client_id: Option<String>,
        github_client_secret: Option<String>,
        http_client: reqwest::Client,
    ) -> Self {
        let google_client = google_client_id
            .zip(google_client_secret)
            .map(|(id, secret)| {
                BasicClient::new(ClientId::new(id))
                    .set_client_secret(ClientSecret::new(secret))
                    .set_auth_uri(
                        AuthUrl::new("https://accounts.google.com/o/oauth2/v2/auth".to_string())
                            .unwrap(),
                    )
                    .set_token_uri(
                        TokenUrl::new("https://www.googleapis.com/oauth2/v3/token".to_string())
                            .unwrap(),
                    )
            });

        let github_client = github_client_id
            .zip(github_client_secret)
            .map(|(id, secret)| {
                BasicClient::new(ClientId::new(id))
                    .set_client_secret(ClientSecret::new(secret))
                    .set_auth_uri(
                        AuthUrl::new("https://github.com/login/oauth/authorize".to_string())
                            .unwrap(),
                    )
                    .set_token_uri(
                        TokenUrl::new("https://github.com/login/oauth/access_token".to_string())
                            .unwrap(),
                    )
            });

        let token_exchange_client = oauth2::reqwest::ClientBuilder::new()
            .redirect(oauth2::reqwest::redirect::Policy::none())
            .timeout(PROVIDER_TIMEOUT)
            .build()
            .unwrap_or_else(|_| oauth2::reqwest::Client::new());

        Self {
            google_client,
            github_client,
            http_client,
            token_exchange_client,
        }
    }

    /// Get the OAuth redirect URL for a provider.
    pub fn get_redirect_url(
        &self,
        provider: &OAuthProvider,
        redirect_url: &str,
    ) -> Result<(String, CsrfToken), ApiError> {
        let client = self.get_client(provider)?;

        let redirect_url = RedirectUrl::new(redirect_url.to_string())
            .map_err(|e| ApiError::InternalError(format!("Invalid redirect URL: {e}")))?;

        let (url, csrf_token) = client
            .authorize_url(CsrfToken::new_random)
            .set_redirect_uri(std::borrow::Cow::Owned(redirect_url))
            .add_scope(match provider {
                OAuthProvider::Google => oauth2::Scope::new("email".to_string()),
                OAuthProvider::GitHub => oauth2::Scope::new("user:email".to_string()),
            })
            .url();

        Ok((url.to_string(), csrf_token))
    }

    /// Check if a provider is configured.
    pub fn is_configured(&self, provider: &OAuthProvider) -> bool {
        match provider {
            OAuthProvider::Google => self.google_client.is_some(),
            OAuthProvider::GitHub => self.github_client.is_some(),
        }
    }

    /// Exchange an authorization code for an access token and fetch user info.
    ///
    /// `redirect_url` must be the one the login started with.
    pub async fn exchange_code(
        &self,
        provider: &OAuthProvider,
        code: &str,
        redirect_url: &str,
    ) -> Result<OAuthUserInfo, ApiError> {
        let client = self.get_client(provider)?;
        let access_token =
            &request_access_token(client, &self.token_exchange_client, code, redirect_url).await?;

        match provider {
            OAuthProvider::Google => fetch_google_user_info(access_token, &self.http_client).await,
            OAuthProvider::GitHub => fetch_github_user_info(access_token, &self.http_client).await,
        }
    }

    fn get_client(&self, provider: &OAuthProvider) -> Result<&ConfiguredClient, ApiError> {
        match provider {
            OAuthProvider::Google => self.google_client.as_ref().ok_or_else(|| {
                ApiError::ServiceUnavailable("Google OAuth not configured".to_string())
            }),
            OAuthProvider::GitHub => self.github_client.as_ref().ok_or_else(|| {
                ApiError::ServiceUnavailable("GitHub OAuth not configured".to_string())
            }),
        }
    }
}

/// Trade the authorization code for an access token.
///
/// RFC 6749 §4.1.3: a redirect_uri sent with the authorization request must be
/// repeated here. Google refuses the exchange without it.
async fn request_access_token(
    client: &ConfiguredClient,
    http_client: &oauth2::reqwest::Client,
    code: &str,
    redirect_url: &str,
) -> Result<String, ApiError> {
    let redirect_url = RedirectUrl::new(redirect_url.to_string())
        .map_err(|e| ApiError::InternalError(format!("Invalid redirect URL: {e}")))?;
    let token = client
        .exchange_code(AuthorizationCode::new(code.to_string()))
        .set_redirect_uri(std::borrow::Cow::Owned(redirect_url))
        .request_async(http_client)
        .await
        .map_err(|e| ApiError::InternalError(format!("Token exchange failed: {e}")))?;
    Ok(token.access_token().secret().clone())
}

async fn fetch_google_user_info(
    access_token: &str,
    http_client: &reqwest::Client,
) -> Result<OAuthUserInfo, ApiError> {
    let resp = http_client
        .get("https://www.googleapis.com/oauth2/v2/userinfo")
        .timeout(PROVIDER_TIMEOUT)
        .header("Authorization", format!("Bearer {access_token}"))
        .send()
        .await
        .map_err(|e| ApiError::InternalError(format!("Google userinfo request failed: {e}")))?;

    if !resp.status().is_success() {
        return Err(ApiError::InternalError(format!(
            "Google userinfo failed: HTTP {}",
            resp.status()
        )));
    }

    let data: GoogleUserInfo = resp
        .json()
        .await
        .map_err(|e| ApiError::InternalError(format!("Google userinfo parse failed: {e}")))?;

    // The callback signs into (or links) the account that owns this email,
    // so an unverified address must never be accepted.
    if !data.verified_email {
        tracing::warn!("Google account email is not verified — rejecting OAuth login");
        return Err(ApiError::Unauthorized(
            "OAuth email address is not verified".to_string(),
        ));
    }

    Ok(OAuthUserInfo {
        provider: OAuthProvider::Google,
        provider_id: data.id,
        email: data.email,
        name: data.name,
    })
}

async fn fetch_github_user_info(
    access_token: &str,
    http_client: &reqwest::Client,
) -> Result<OAuthUserInfo, ApiError> {
    let resp = http_client
        .get("https://api.github.com/user")
        .timeout(PROVIDER_TIMEOUT)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("User-Agent", "fullstackhex")
        .send()
        .await
        .map_err(|e| ApiError::InternalError(format!("GitHub user request failed: {e}")))?;

    if !resp.status().is_success() {
        return Err(ApiError::InternalError(format!(
            "GitHub user failed: HTTP {}",
            resp.status()
        )));
    }

    let user: GitHubUser = resp
        .json()
        .await
        .map_err(|e| ApiError::InternalError(format!("GitHub user parse failed: {e}")))?;

    // Always consult /user/emails: it is the only response that says whether
    // an address is verified. Prefer the public profile email when it is
    // verified, otherwise the verified primary.
    let emails = fetch_github_emails(access_token, http_client).await?;
    let email = match select_github_email(user.email.as_deref(), emails) {
        Some(e) => e,
        None => {
            tracing::warn!("GitHub account has no verified primary email — rejecting OAuth login");
            return Err(ApiError::Unauthorized(
                "OAuth email address is not verified".to_string(),
            ));
        }
    };

    Ok(OAuthUserInfo {
        provider: OAuthProvider::GitHub,
        provider_id: user.id.to_string(),
        email,
        name: user.name.or(Some(user.login)),
    })
}

async fn fetch_github_emails(
    access_token: &str,
    http_client: &reqwest::Client,
) -> Result<Vec<GitHubEmail>, ApiError> {
    let resp = match http_client
        .get("https://api.github.com/user/emails")
        .timeout(PROVIDER_TIMEOUT)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("User-Agent", "fullstackhex")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("GitHub email request failed: {e}");
            return Err(ApiError::InternalError(format!(
                "GitHub email request failed: {e}"
            )));
        }
    };

    if !resp.status().is_success() {
        tracing::warn!("GitHub email endpoint returned HTTP {}", resp.status());
        return Err(ApiError::InternalError(format!(
            "GitHub email request failed: HTTP {}",
            resp.status()
        )));
    }

    let emails: Vec<GitHubEmail> = match resp.json().await {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("GitHub email parse failed: {e}");
            return Err(ApiError::InternalError(format!(
                "GitHub email parse failed: {e}"
            )));
        }
    };
    Ok(emails)
}

#[derive(Debug, Deserialize)]
struct GoogleUserInfo {
    id: String,
    email: String,
    #[serde(default)]
    verified_email: bool,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubUser {
    id: i64,
    login: String,
    email: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubEmail {
    email: String,
    primary: bool,
    #[serde(default)]
    verified: bool,
}

/// Choose the email to sign in with: the public profile email if GitHub lists
/// it as verified, else the verified primary. Unverified addresses are never
/// returned.
fn select_github_email(public: Option<&str>, emails: Vec<GitHubEmail>) -> Option<String> {
    if let Some(p) = public
        && emails
            .iter()
            .any(|e| e.verified && e.email.eq_ignore_ascii_case(p))
    {
        return Some(p.to_string());
    }
    emails
        .into_iter()
        .find(|e| e.primary && e.verified)
        .map(|e| e.email)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gh(email: &str, primary: bool, verified: bool) -> GitHubEmail {
        GitHubEmail {
            email: email.to_string(),
            primary,
            verified,
        }
    }

    #[test]
    fn callback_url_is_built_from_the_base() {
        let google = OAuthProvider::Google;
        let expected = "http://localhost:8001/auth/oauth/google/callback";
        assert_eq!(
            callback_url("http://localhost:8001/auth/oauth", &google),
            expected
        );
        assert_eq!(
            callback_url("http://localhost:8001/auth/oauth/", &google),
            expected
        );
        assert_eq!(callback_url(expected, &google), expected);
    }

    /// The token request must repeat the redirect_uri of the authorization request.
    #[tokio::test]
    async fn token_request_repeats_the_redirect_uri() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_url = format!("http://{}/token", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            // The form body is the last thing sent; "code=" is always in it.
            while !String::from_utf8_lossy(&request).contains("code=c0de") {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0, "connection closed early");
                request.extend_from_slice(&buf[..n]);
            }
            let body = r#"{"access_token":"tok","token_type":"bearer"}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        let client = BasicClient::new(ClientId::new("id".to_string()))
            .set_client_secret(ClientSecret::new("secret".to_string()))
            .set_auth_uri(AuthUrl::new("http://127.0.0.1/auth".to_string()).unwrap())
            .set_token_uri(TokenUrl::new(token_url).unwrap());
        let token = request_access_token(
            &client,
            &oauth2::reqwest::Client::new(),
            "c0de",
            "http://localhost:8001/auth/oauth/google/callback",
        )
        .await
        .unwrap();
        assert_eq!(token, "tok");
        let request = server.await.unwrap();
        assert!(
            request.contains(
                "redirect_uri=http%3A%2F%2Flocalhost%3A8001%2Fauth%2Foauth%2Fgoogle%2Fcallback"
            ),
            "{request}"
        );
    }

    #[test]
    fn github_unverified_primary_is_rejected() {
        let emails = vec![gh("victim@example.com", true, false)];
        assert_eq!(select_github_email(None, emails), None);
    }

    #[test]
    fn github_unverified_public_email_falls_back_to_verified_primary() {
        let emails = vec![
            gh("victim@example.com", false, false),
            gh("me@example.com", true, true),
        ];
        assert_eq!(
            select_github_email(Some("victim@example.com"), emails),
            Some("me@example.com".to_string())
        );
    }

    #[test]
    fn github_verified_public_email_is_used() {
        let emails = vec![
            gh("Pub@Example.com", false, true),
            gh("me@example.com", true, true),
        ];
        assert_eq!(
            select_github_email(Some("pub@example.com"), emails),
            Some("pub@example.com".to_string())
        );
    }

    #[test]
    fn github_email_missing_verified_field_is_treated_as_unverified() {
        let emails: Vec<GitHubEmail> =
            serde_json::from_str(r#"[{"email":"a@b.com","primary":true}]"#).unwrap();
        assert_eq!(select_github_email(None, emails), None);
    }

    #[test]
    fn google_userinfo_defaults_to_unverified() {
        let info: GoogleUserInfo = serde_json::from_str(r#"{"id":"1","email":"a@b.com"}"#).unwrap();
        assert!(!info.verified_email);
    }

    #[test]
    fn provider_display_google() {
        assert_eq!(OAuthProvider::Google.to_string(), "google");
    }

    #[test]
    fn provider_display_github() {
        assert_eq!(OAuthProvider::GitHub.to_string(), "github");
    }

    #[test]
    fn oauth_service_unconfigured() {
        let svc = OAuthService::new(None, None, None, None, reqwest::Client::new());
        assert!(!svc.is_configured(&OAuthProvider::Google));
        assert!(!svc.is_configured(&OAuthProvider::GitHub));
    }

    #[test]
    fn oauth_service_google_configured() {
        let svc = OAuthService::new(
            Some("id".to_string()),
            Some("secret".to_string()),
            None,
            None,
            reqwest::Client::new(),
        );
        assert!(svc.is_configured(&OAuthProvider::Google));
        assert!(!svc.is_configured(&OAuthProvider::GitHub));
    }

    #[test]
    fn oauth_service_github_configured() {
        let svc = OAuthService::new(
            None,
            None,
            Some("gh-id".to_string()),
            Some("gh-secret".to_string()),
            reqwest::Client::new(),
        );
        let (url, _csrf) = svc
            .get_redirect_url(
                &OAuthProvider::GitHub,
                "http://localhost:8001/auth/oauth/github/callback",
            )
            .unwrap();
        assert!(url.starts_with("https://github.com/login/oauth/authorize"));
        assert!(url.contains("client_id=gh-id"));
        assert!(url.contains("scope=user%3Aemail"));
        assert!(url.contains("redirect_uri"));
    }

    #[test]
    fn get_redirect_url_unconfigured_provider() {
        let svc = OAuthService::new(None, None, None, None, reqwest::Client::new());
        let err = svc
            .get_redirect_url(&OAuthProvider::Google, "http://localhost/cb")
            .unwrap_err();
        assert!(matches!(err, ApiError::ServiceUnavailable(_)));
    }

    #[test]
    fn oauth_user_info_serialization() {
        let info = OAuthUserInfo {
            provider: OAuthProvider::Google,
            provider_id: "12345".to_string(),
            email: "test@example.com".to_string(),
            name: Some("Test User".to_string()),
        };
        let json = serde_json::to_string(&info).unwrap();
        let decoded: OAuthUserInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.provider, OAuthProvider::Google);
        assert_eq!(decoded.email, "test@example.com");
        assert_eq!(decoded.name.unwrap(), "Test User");
    }
}
