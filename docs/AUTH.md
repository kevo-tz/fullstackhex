# Auth

Authentication via JWT access tokens + refresh token rotation + OAuth2 login.

## Quick Start

```bash
# Generate a secure secret
openssl rand -hex 32

# Add to .env
JWT_SECRET=<your-secret>
```

Auth is disabled when `JWT_SECRET` is unset or `CHANGE_ME`. The health dashboard shows auth status.

## Configuration

| Env Var | Default | Description |
|---------|---------|-------------|
| `JWT_SECRET` | — | Required. 64-char hex recommended. |
| `JWT_ISSUER` | `fullstackhex` | Issuer claim in tokens. |
| `JWT_EXPIRY` | `900` | Access token lifetime in seconds (15 min). |
| `JWT_REFRESH_EXPIRY` | `604800` | Refresh token lifetime (7 days). |
| `OAUTH_REDIRECT_URL` | `http://localhost:8001/auth/oauth` | Base of the OAuth callback URLs; `/{provider}/callback` is appended. |
| `AUTH_MODE` | `both` | `bearer`, `cookie`, or `both`. Bearer takes precedence in `both` mode. |

## Endpoints

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| POST | `/auth/register` | None | Create user with email/password. |
| POST | `/auth/login` | None | Login, returns JWT + refresh token. |
| POST | `/auth/logout` | Login or refresh token | Revokes the access tokens, the refresh token and the session of this client, and clears its cookies. Works with the refresh token alone, after the access token has expired. |
| POST | `/auth/refresh` | None | Exchange a refresh token (JSON body or cookie) for a new JWT and refresh token. Browsers also get a new session. |
| GET | `/auth/me` | Required | Return current user info. |
| DELETE | `/auth/me` | Required | Delete the account and revoke all its sessions and tokens. |
| POST | `/auth/forgot-password` | None | Request password reset (Redis token, 1h TTL, rate-limited). |
| POST | `/auth/reset-password` | None | Reset password with token from email. Revokes all sessions and tokens of the user. |
| GET | `/auth/providers` | None | List configured OAuth providers. |
| GET | `/auth/oauth/{provider}` | None | Start OAuth login (google, github). |
| GET | `/auth/oauth/{provider}/callback` | None | OAuth callback. A browser is sent on to the frontend; other clients get JSON. |

## OAuth Providers

### Google

1. Create OAuth 2.0 credentials in [Google Cloud Console](https://console.cloud.google.com/apis/credentials).
2. Set redirect URI: `http://localhost:8001/auth/oauth/google/callback`.
3. Add to `.env`:
   ```
   GOOGLE_CLIENT_ID=your-client-id
   GOOGLE_CLIENT_SECRET=your-client-secret
   ```

### GitHub

1. Create OAuth App in [GitHub Developer Settings](https://github.com/settings/developers).
2. Set callback URL: `http://localhost:8001/auth/oauth/github/callback`.
3. Add to `.env`:
   ```
   GITHUB_CLIENT_ID=your-client-id
   GITHUB_CLIENT_SECRET=your-client-secret
   ```

### Production

nginx serves the backend under `/api/`, so set `OAUTH_REDIRECT_URL=https://<host>/api/auth/oauth` and register `https://<host>/api/auth/oauth/{provider}/callback` with the provider.

The login start sets a short-lived `oauth_state` cookie, and the callback must come from the browser that holds it. Otherwise an attacker could sign a victim into the attacker's account.

### Account linking

An OAuth login is accepted only with an email the provider reports as verified (Google `verified_email`; GitHub: the public email if `/user/emails` lists it as verified, otherwise the verified primary).

An OAuth login signs into an existing account only when that account was created with the same provider. If the email belongs to a password account or to the other provider, the callback returns `409 Conflict` and the user must sign in the way the account was created. There is no automatic cross-provider linking.

## Brute-Force Protection

Progressive backoff on login failures per IP:

- 5 failures → 60s block
- 10 failures → 5min block
- 20 failures → 30min block

Backoff is checked before the rate limit. Rate limits: 5 attempts per email per 5min, 10 attempts per IP per 5min.

## Registration Timing Side-Channel

The `/auth/register` endpoint checks the rate limit before input validation. A rate-limited request returns 429 instantly (~50ms faster than the 422 returned by invalid input). An attacker who observes response timing can distinguish already-rate-limited emails from novel emails.

This is a documented inherent tradeoff:
- **Rate-limit-first** (current): Prevents attackers from probing email existence via timing, but leak rate-limit status via timing.
- **Validate-first** (alternative): Leaks email existence via timing (422 for invalid vs 409 for existing), but hides rate-limit status.

Either choice leaks information. Rate-limit-first is preferred because (a) rate-limit status changes over time (less useful to attackers) and (b) it protects backend resources by rejecting flood traffic before parsing request bodies.

## CSRF Protection

When `AUTH_MODE=cookie`, state-changing endpoints (POST/PUT/DELETE/PATCH) require an `X-CSRF-Token` header matching the `csrf_token` cookie. Double-submit pattern with constant-time comparison.

Bearer mode does not require CSRF — the browser cannot implicitly send the `Authorization` header.

## Python Sidecar HMAC Trust

The Rust backend forwards authenticated user identity to the Python sidecar over a Unix socket via signed headers. `PythonSidecar::get_with_auth(path, SidecarIdentity { .. })` signs each attempt itself with `SIDECAR_SHARED_SECRET`:

```
X-User-Id: <user_id>
X-User-Email: <email>
X-User-Name: <name>
X-Timestamp: <unix seconds>
X-Nonce: <uuid, new per attempt>
X-Auth-Signature: hex HMAC-SHA256(SIDECAR_SHARED_SECRET, payload)

payload = compact JSON, keys sorted, raw UTF-8:
  {"email","method","name","nonce","path","timestamp","user_id"}
  where path is the request-target as sent (path plus any ?query)
```

The sidecar rebuilds the payload from the request it received, so a signature is bound to one method, one request-target and one nonce. It rejects timestamps more than 30 s from its clock, requires `X-Nonce`, and records each nonce in Redis for 90 s to reject replays. Set `SIDECAR_SHARED_SECRET` in `.env` and ensure both processes share the same value. Both sides pin the format with a shared test vector (`backend/py-sidecar/src/signing.rs`, `py-api/tests/test_hmac_middleware.py`).

## Session Config

Sessions are stored in Redis with configurable TTL. Session cookies are `HttpOnly`, `SameSite=Lax`, `Path=/`.

Logout destroys the Redis session, deletes the refresh token, blacklists the JTI of the access tokens, and clears the cookies.

A password reset or account deletion records the time in `user_revoked:{user_id}`. Every token of a login made before that time is refused. A token carries the time of its login in milliseconds (`auth_ms`), and a refresh passes that time on, so a login or refresh that runs at the same moment as the reset does not survive it. With several backends their clocks must agree (NTP): a login counts as made before the reset by the time of the server it was made on.

Each backend process remembers a session it read for 30 seconds. With several backend processes, a session that was ended through one of them can work for that long on another.

In the browser, `frontend/src/lib/session.ts` refreshes an expired login once and repeats the request.

## WebSocket Auth

The `/live` WebSocket endpoint supports two authentication methods, matching the `AUTH_MODE` env var used by HTTP routes. When `JWT_SECRET` is unset or `CHANGE_ME`, WS auth is disabled and the endpoint is public (same as HTTP auth).

### Browser Clients (Cookie)

Browser `WebSocket` API sends cookies automatically during the upgrade handshake. The `session=` cookie is extracted from the `Cookie` header, the `Session` struct is looked up in Redis, and the `user_id` is returned directly (JWT re-validation is skipped — the session is authoritative once established). This works transparently for logged-in dashboard users.

### Non-Browser Clients

The `/live` endpoint authenticates via a valid JWT passed as a `?token=` query parameter during the WebSocket upgrade handshake, or via session cookie for clients that have one. Programmatic clients (mobile, CLI) can authenticate by obtaining a JWT from the HTTP API and passing it as `ws://host/api/live?token=<jwt>`.

### Origin Check

With `ALLOWED_ORIGIN` set, the handshake's `Origin` must equal it exactly. Without it, a handshake that carries an `Origin` header (every browser does) must be same-origin with the `Host` it reached; clients that send no `Origin` are allowed. The Vite dev proxy rewrites `Host`, so `.env.example` sets `ALLOWED_ORIGIN=http://localhost:4321` for development. The bundled nginx configs forward `Host $http_host` on `/api/`, so a non-default HTTPS port (`HTTPS_PORT`) still matches; a proxy that strips the port from `Host` must set `ALLOWED_ORIGIN` (passed through in `compose/prod.yml`).

A `?token=` JWT that was blacklisted by logout is rejected.

### Auth Failure

When no valid credentials are provided and auth is configured, the server returns HTTP 401. The frontend's `connectLiveStream()` detects the failed upgrade and falls back to HTTP polling automatically.
