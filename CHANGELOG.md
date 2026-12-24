# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

### Security
- **Logout ends every credential the browser held**: the refresh token and the cookie session are revoked too. Before, a copied refresh token kept working after logout. It also works after the access token has expired, with the refresh token alone.
- **Password reset and account deletion revoke all tokens** of the user, including refresh tokens (`user_revoked:{user_id}`). A login or refresh that runs at the same moment does not survive it either: tokens carry the time of their login in milliseconds (`auth_ms`).
- **OAuth login is bound to the browser that started it** with an `oauth_state` cookie, so an attacker cannot sign a victim into the attacker's account.
- **`/api/metrics` is no longer public** through nginx.
- **Error answers do not repeat Redis, database or storage error texts**: the reason is logged, the client gets only what failed.
- **`compose/nginx/certs/` and `certbot-data/` are ignored by Git**, so private keys cannot be committed by accident.
- **Frontend libraries with known vulnerabilities updated** (87 advisories, 11 left, none of them critical). Astro now needs Node.js 22.23.4 or later. A new `bun-audit` job in CI fails on high and critical ones.
- **Backups are readable for their owner only.**
- **Multipart storage routes validate the key and upload ID**: `PUT /storage/multipart/{key}/{upload_id}/part/{n}`, `.../complete` and `DELETE /storage/multipart/{key}/{upload_id}` now apply the same path-traversal check as the other storage routes. Previously a `..` key escaped the `users/{id}/` prefix once the S3 URL was built. The upload ID is rejected if it carries `&`, `#`, `?`, `%`, whitespace or control characters, which would change the signed S3 query. `GET /storage?prefix=` validates the prefix too.

- **OAuth requires a verified email**: the OAuth callback signs into the account that owns the provider email, but it accepted unverified addresses. A GitHub user could set someone else's address as an unverified primary email and sign into that account. Google logins now require `verified_email`. GitHub logins use the public profile email only if `/user/emails` lists it as verified, otherwise the verified primary, and are rejected with 401 when there is neither.
- **WebSocket `?token=` honours logout**: a blacklisted (logged-out) access token can no longer open `/ws`.
- **Sidecar signatures bind the request** (protocol change): the HMAC payload now also covers `method`, the request-target `path` and the `nonce`, and `X-Nonce` is required and de-duplicated for every method. Previously a captured header set could be replayed within 30 s against any sidecar endpoint with a fresh nonce. `PythonSidecar` now signs each attempt itself (`get_with_auth(path, SidecarIdentity { .. })`, secret from `SIDECAR_SHARED_SECRET` or `with_shared_secret`); `auth::middleware::{compute,verify}_auth_signature` are removed in favour of `py_sidecar::signing`.
- **No cross-provider OAuth account linking**: an OAuth login signs into an existing account only if that account was created with the same provider. An email that belongs to a password account or the other provider gets `409 Conflict`.
- **WebSocket same-origin by default**: without `ALLOWED_ORIGIN`, a handshake with an `Origin` header must match the `Host` it reached. `.env.example` sets `ALLOWED_ORIGIN=http://localhost:4321` for the Vite dev proxy. nginx now forwards `Host $http_host` on `/api/` so non-default HTTPS ports still match, and `compose/prod.yml` passes `ALLOWED_ORIGIN` through.

### Fixed
- **Browser logins ended after 15 minutes**: pages now refresh an expired login once and repeat the request. The refresh request itself was answered with 400 (JSON content type, empty body).
- **All storage uploads failed on RustFS** with 411 (no `Content-Length`), presigned URLs with 403, and multipart uploads could not be completed. Keys with special characters, listing and paging work too.
- **Pub/sub subscribers received the messages of every channel** and stopped for good after a burst or a lost connection.
- **`/health` called storage `ok` without asking it**: it now needs an answer within 2 seconds, valid credentials and the bucket.
- **The Python sidecar image installed the newest libraries on Python 3.15**, which no test had run. It now has Python 3.14 and the versions of `uv.lock`, like CI.
- **An overloaded database gave `500 Internal server error`**: when no connection is free in time, `/auth` and `/notes` now answer 503 "Try again in a moment".
- **`/health` waited 5 seconds for a silent Python sidecar or Redis**, as long as the container health check allows: now 2.
- **The frontend image crashed on start when built with Bun 1.5** (`Cannot find package 'zod'`): `zod` is now a direct dependency, and CI builds and starts the image.
- **The frontend image held libraries for musl Linux that it cannot use** (about 85 MB): `bun.lock` names the C library of each platform package again.
- **Dependabot could not update the frontend**: it was set to `npm`, which does not update `bun.lock` and now fails on every run. It is set to `bun`.
- **Maintenance mode and request metrics missed `/auth`, `/storage` and `/notes`.**
- **`install.sh` deleted an existing folder** with the name of the new project. It also accepted every tool version, and `--dry-run` crashed.
- **`scripts/restore.sh` did not restore Redis**: Redis overwrote the copied dump. A failing PostgreSQL restore left half a database; it is now one transaction. A damaged dump leaves the current Redis data in place. `backup.sh` and `restore.sh` were not executable.
- **`make down` stopped every `uvicorn`, `astro dev` and `bun run dev` on the machine**, also those of other projects.
- **The sidecar socket from `.env` was ignored by `make dev`**, and a password with a quote broke the password sync.
- **Production compose stack**: the backend lacked most of its settings (auth, storage, proxy trust), the frontend health check called a missing `wget`, uploads over 1 MB were refused, assets came without security headers, and renewed certificates were never used.
- **RustFS ignored `RUSTFS_CORS_ORIGINS` in production** (wrong variable name).
- **A slow first start of PostgreSQL** made `make dev` give up.
- **A second `make dev` stopped the one already running** when its port check failed.
- **Deploy docs** did not say how the server gets its first certificate, without which nginx does not start.
- **Notes**: too long titles count characters, not bytes, and a NUL character is answered with 422 instead of 500. Error messages from the API are shown.
- **py-api** keeps its Redis client when Redis is down at startup, and `/metrics` covers all workers.
- **Docs**: production commands name `--env-file .env`; secret rotation recreates containers, as `restart` keeps the old values.
- **First-time OAuth sign-up failed with 500**: the OAuth upsert bound the new user id as `text` into the `uuid` column (`column "id" is of type uuid but expression is of type text`), so every new Google/GitHub user got a 500. The id is now cast with `$1::uuid`; a real-DB test covers the query.
- **Sidecar HMAC with non-ASCII names**: py-api rebuilt the signed payload with `ensure_ascii=True` from latin-1-decoded headers, so every sidecar call for a user named e.g. "José" failed with 401. It now matches the Rust payload byte for byte, pinned by a shared test vector on both sides.
- **WebSocket per-user slot leak**: the per-user connection count was taken at validation but released only inside the socket task, so upgrades that never completed leaked a slot until the user hit the limit. The slot is now released when the permit is dropped.
- **Multipart upload IDs are percent-encoded** in the S3 query string, so IDs containing `+`, `/` or `=` sign and route correctly.

### Changed
- **Dependabot waits two weeks** before it suggests a new version (`cooldown`).
- **Frontend image** is half the size (1.32 GB to 635 MB): no development packages, no second copy of all files.
- **Docker builds no longer send `target/` and `node_modules/`** of subfolders to Docker.
- **Three redundant indexes dropped** (migration 004): inserting notes is about 12 % faster.
- **`GET /storage` returns keys without the internal `users/{id}/` prefix**, `expiry_secs` must be 1 to 604800, and uploads over 10 MB get 413.
- **CI workflow shellcheck warnings** (unused loop variables, an unused `resp`, an unquoted `$(git ls-files)`) fixed; actionlint is clean.
- **Integration tests fail instead of skipping in CI**: with `REQUIRE_SERVICES` set (CI sets it), a test whose Postgres or Redis is unreachable fails rather than printing `SKIP` and passing.
- **No Redis blacklist lookup for cookie sessions**: cookie-authenticated requests carry no JWT ID, so the per-request `blacklist:` lookup with an empty key is skipped.

## [0.14.7] - 2026-08-14

### Security
- **Password reset tokens no longer logged**: `forgot-password` logs only the `user_id`, not the reset token — previously anyone with log access could reset a user's password
- **Client IP now derived from the connection peer**: rate limiting uses the real peer address instead of collapsing to `"unknown"` when `TRUST_PROXY` is unset. Forwarded headers (`X-Forwarded-For`/`X-Real-IP`) are only trusted when the direct peer is loopback/private (the reverse proxy), preventing IP spoofing from public clients
- **Presign method allowlist**: `/storage/presign` now accepts only `GET`/`PUT` and rejects other methods with a validation error

### Fixed
- **Register race returns 409 instead of 500**: a concurrent registration for an already-taken email now maps the database unique-violation to `409 Conflict` instead of a `500 Internal Server Error`

### Changed
- **Multipart upload parts now stream**: `upload_part` streams the request body with `UNSIGNED-PAYLOAD` instead of buffering the full part in memory before signing
- **base64 crate replaces hand-rolled base64url** for keyset pagination cursors (removes ~60 lines of custom encode/decode)

### Added
- Tests for streaming multipart upload (success + error status) and concurrent duplicate registration (asserts exactly one `201` and the rest `409`, never `500`)

## [0.14.6] - 2026-05-27

### Added
- **Docker image digest bumps**: node (`424cafd`→`1e738cb`), python (`7a50012`→`c845af9`), rust (`39d8cb3`→`0861191`), debian (`109e2c6`→`b6e2a15`) — picks up latest OS and runtime patches

### Changed
- **astro bumped to 6.3.8** (was 6.3.3) — latest stable
- **serde_json bumped to 1.0.150** (was 1.0.149)
- **reqwest bumped to 0.13.4** (was 0.13.3) — fixes CI dependency audit failure

### Fixed
- **Hardcoded JWT secret in WebSocket test**: detect-secrets flagged `"test-secret-for-ws-token"` — replaced with `uuid::Uuid::new_v4()`; both WS test helpers now use dynamic secrets (live.rs)
- **Duplicate services array in health.ts**: `aggregateHealth()` now reuses exported `SERVICE_IDS` constant instead of redefining it
- **Missing feature_flags forwarding**: `aggregateHealth()` now passes through `feature_flags` from the backend health response

## [0.14.5] - 2026-05-27

### Added
- **`make check` and `make lint` targets**: `make check` runs lint + test (matching CI gate); `make lint` runs all lint/format/typecheck in one command
- **`scripts/lint.sh`**: standalone lint script matching CI lint steps
- **Cache tests**: `health_python` cache module now covered with unit tests

### Changed
- **Backend decomposed**: `api/src/lib.rs` split into `health.rs` (459 lines), `middleware.rs` (53 lines), `fallback.rs` (21 lines) — modular health, maintenance, and dev-user middleware
- **Frontend health simplified**: `aggregateHealth()` now calls `/health` once instead of fanning out to 6 individual endpoints — fewer requests, simpler code
- **RustFS image**: bumped from `1.0.0-beta.3` to `1.0.0-beta.4` in dev and prod compose files
- **`scripts/down.sh`**: force-cleans used ports on shutdown
- **`make bench`**: improved presentation and performance

### Fixed
- **WS auth via `?token=`**: frontend now passes JWT as query param to WebSocket upgrade — fixes auth gating on `/live`
- **Trace ID propagation**: restored `x-trace-id` header forwarding in `health_python` endpoint
- **Eager-init Prometheus metrics**: counters created at startup instead of on first request — prevents missing-metric gaps in dashboards
- **Integration test thread safety**: switched from `RwLock` to `Mutex` in shared test state — eliminates write-write contention
- **Test assertion fix**: updated expected status from `"error"` to `"disabled"` for auth-disabled fallback route
- **Rustfmt and clippy warnings**: all formatting and lint warnings resolved across backend
- **Python ruff and syntax fixes**: address code review findings — Python syntax, health cache race

## [0.14.4] - 2026-05-20

### Security
- **CSRF mismatch now returns 403**: Cookie auth failure (missing/wrong CSRF token) no longer silently falls through to bearer auth — returns `403 Forbidden` immediately
- **OAuth state validation**: `parse_stored_oauth_state` rejects valid JSON without a `"provider"` field — prevents state injection attacks
- **Refresh token entropy**: All refresh token generators now use `getrandom(32)` + hex (256-bit cryptographic entropy) instead of `uuid::Uuid::new_v4()`
- **CSP lockdown**: nginx adds `frame-src 'none'`, `object-src 'none'`, `connect-src`, `img-src`, `base-uri`, `form-action`, `report-uri`; Astro `styleDirective` drops `'unsafe-inline'`
- **CSP default-src removed**: removed from nginx to prevent blocking Astro nonce-based inline scripts/styles — dual-policy CSP enforced independently by browser

### Added
- **sqlx error conversion**: `From<sqlx::Error>` for `ApiError` behind `sqlx-conv` feature — `RowNotFound→NotFound`, `PoolTimedOut/PoolClosed→ServiceUnavailable`
- **Integration tests**: 13 new tests for forgot_password, reset_password, delete_account, oauth_callback — verify error paths and success flows

### Changed
- **Cookie dedup**: extracted `set_auth_cookies()` helper — removed ~60 lines of duplicate cookie-set logic across register, login, refresh, oauth_callback

### Performance
- **Redis Lua scripts**: `session_create` now atomic (SET+SADD+EXPIRE in one round-trip); `backoff_check` uses Lua (GET+TTL) with stale-key cleanup
- **Batch session destroy**: `session_destroy_all_for_user` uses RENAME + SMEMBERS + batch DEL instead of per-session loop

### Fixed
- **Stale backoff keys**: `backoff_check` Lua handles TTL=-1 (key with no expiry) — deletes and returns -1 instead of leaking stale keys

## [0.14.3] - 2026-05-18

### Fixed
- **Health disclosure**: `version`, `fix`, and detailed `error` messages stripped from all health endpoints (`/health`, `/health/db`, `/health/redis`, `/health/storage`, `/health/python`, `/health/auth`); detailed errors logged server-side with `tracing::warn!`
- **`axum::serve` type error**: `build_router` now returns `Router<()>` (via early `.with_state()`) instead of `Router<Arc<AppState>>` — Axum 0.8.9 requires a unit-state router for `serve`

### Changed
- **Health values**: `format_health_value` and `sidecar_error_json` strip infrastructure fields at value-construction level, ensuring all response paths are safe
- **Tests**: 4 health-route integration tests updated to match stripped response shape (no more `version`/`error` field assertions)

## [0.14.2] - 2026-05-18

### Fixed
- **Prometheus label cardinality**: Python sidecar endpoint label normalized via `_UUID_PATTERN` regex — prevents explosion from dynamic path segments
- **`register_metrics()` ordering**: moved from module level into `lifespan` — safe startup sequence, no duplicate-call errors

### Changed
- **py-api tests**: all converted from `def test_*` + `asyncio.run(...)` to `async def test_*` + `await` using `pytest-asyncio` with `asyncio_mode = "auto"`

## [0.14.1] - 2026-05-18

### Changed
- **AppState split**: factored into `HealthState` (db, redis, sidecar, gauge_task, feature_flags) and `WebSocketState` (connection_permits, idle_timeout, shutdown, user_connections, per_user_max); `FromRef` impls for Axum sub-state extraction
- **Router modularization**: `build_router` split into `health_routes()`, `auth_routes()`, `storage_routes()`, `notes_routes()` — each produces a typed sub-router
- **WS user tracking**: `Arc<Mutex<HashMap>>` → `Arc<RwLock<HashMap>>` — async-friendly, no lock contention for readers

## [0.14.0] - 2026-05-18

### Changed
- **Domain decoupling**: `From<cache::CacheError>` / `From<db::DbError>` moved behind optional feature gates `cache-conv` / `db-conv` in the domain crate; domain compiles without cache/db when features disabled

## [0.13.7] - 2026-05-17

### Fixed
- **WsUserGuard mutex**: switched from `tokio::sync::Mutex::try_lock()` to `std::sync::Mutex::lock().unwrap()` — the connection counter is now guaranteed to decrement on drop, preventing slow connection-count inflation under contention
- **Session deserialization**: added old-format JWT fallback in `cookie_authenticated()` — users with pre-v0.13.7 sessions don't need to re-authenticate after deploy
- **JWT fallback removed**: cleared the v0.13.7 migration fallback — all sessions are now `Session` structs in Redis

### Docs
- **AUTH.md**: updated WS auth section — Bearer token query param was removed; WS is cookie-only now
- **TODOS.md**: all three items marked `[DONE]`

## [0.13.6] - 2026-05-16

### Added
- **Integration tests**: notes CRUD, token refresh lifecycle, rate limiting by email/IP — 7 new test files across backend
- **Profile page**: client-side auth-gated `/profile` with user info display and logout
- **Playwright e2e suites**: auth, dashboard, and notes spec files with cookie + bearer auth modes
- **Proptest regression seeds**: committed `proptest-regressions/` files under auth, cache, domain, api

### Fixed
- **Home page redirect loop**: `fetchUser()` in Layout.astro uses `origFetch` directly — stops 401 interceptor from redirecting unauthenticated users to `/login` on every page load
- **Storage Docker image**: pinned rustfs version in dev compose
- **Redis password leak**: masked password in `ps aux` output
- **Fetch interceptor scope**: redirect-to-login only triggers for `/api/*` paths — non-API fetches pass through unchanged
- **OAuth race condition**: `ON CONFLICT` upsert prevents concurrent registration crashes
- **WebSocket hardening**: Origin matching, client blacklist, guard order — closes WS-level attack surface
- **Cookie parsing**: `.expect()` replaced with fallible helper — no more panics on malformed cookies
- **`HttpOnly` removed from `csrf_token`**: lets JS read CSRF token for programmatic form submission
- **WS PII guard**: error details sanitized in health broadcast messages
- **Toast component**: `innerHTML` replaced with `textContent` and DOM API — prevents XSS
- **Alertmanager config**: fixed sub-route YAML nesting
- **scripts/config.sh**: `exit` → `return` when sourced; removed `set -o allexport`
- **Playwright selector**: updated auth spec selector for profile page routing

### Changed
- **Rate limit thresholds**: extracted to configuration via env vars — no hardcoded limits
- **Notes error handling**: unified all error paths through `ApiError` — consistent JSON error shapes
- **Cookie parsing**: `fallible` helper pattern replaces bare `.expect()` across auth crate
- **ApiError IntoResponse**: feature-gated behind `domain/api` — crate-boundary clean
- **ESLint config**: `playwright.config.ts` included in tsconfig for lint coverage

### Performance
- **COUNT + pagination query**: combined into single window function — one round-trip instead of two
- **WS broadcasts parallelized**: per-user WS quota check and increment in one critical section; fire-and-forget fan-out
- **Composite index**: `(user_id, created_at)` on notes for paginated queries
- **Proptest string strategies**: bounded to avoid wasteful multi-KB generation

## [0.13.4] - 2026-05-14

### Changed
- **CLAUDE.md**: added pre-push check reminder — run `bash scripts/pre-push-check.sh` before any `git push`

---

## [0.13.3] - 2026-05-14

### Added
- **ESLint + TypeScript configs**: new `eslint.config.mjs`, `knip.json`, expanded `tsconfig.json` — enables lint and dead-code detection in frontend CI
- **`public/styles/layout.css`**: extracted global layout styles from inline `index.astro` — enables CSS reuse and caching
- **CSS focus styles**: visible `:focus-visible` outlines across all interactive elements — keyboard accessibility
- **`.cargo/audit.toml`**: cargo-audit configuration for Rust dependency vulnerability scanning
- **py-api lifespan tests**: `test_lifespan_calls_setup_logging`, `test_register_metrics_creates_counters`, `test_register_metrics_idempotent` — covers FastAPI lifespan refactor

### Changed
- **Dep updates (frontend)**: 8 outdated deps bumped — Astro 6.1→6.5, Vitest 3.1→3.2, Playwright 1.53→1.56
- **Dep updates (Rust)**: lockfile refreshed for semver-compatible patches via `cargo update`
- **`prometheus-client` range widened**: `<0.27` to accommodate upstream releases
- **CI consolidation**: Python sidecar startup removed from CI (socket tests now run inline), Redis service added, smoke job merged into frontend job
- **Test runner migration**: bun:test fully replaced by vitest — all 61 `.vitest.ts` tests restored to CI config
- **CI commands restored**: broken `bun run lint`/`typecheck`/`build` commands fixed
- **py-api lifespan pattern**: `@app.on_event("startup")` → `FastAPI(lifespan=lifespan)` — official FastAPI pattern
- **py-api version**: health endpoint reads version from installed package metadata instead of hardcoded string
- **Redis test helpers extracted**: shared `test_util.rs` with `require_redis_url()` and `test_client()` — tests skip gracefully when Redis is unavailable
- **Cache tests un-ignored**: 7 Redis tests switched from `#[ignore]` to conditional skip via `require_redis_url()`
- **py-sidecar socket tests un-ignored**: 8 socket integration tests switched from `#[ignore]` to `#[serial]` — run as part of normal suite
- **`sqlx-cli` install**: switched to `taiki-e/install-action` for faster CI

### Fixed
- **3 security vulns**: resolved in frontend dependencies
- **5 unused TS imports/vars**: removed — cleans up lint noise
- **1 dead e2e test**: deleted `full_socket_communication` — returns before assertion, no coverage value
- **Stale `#[ignore]` comments**: corrected in CI workflows
- **`health_python_ok_with_mock_socket`**: removed stale `#[ignore]`, added `#[serial]` guard
- **`_metrics_registered` state**: reset between py-api test runs to prevent cross-test pollution
- **`layout.css` regression**: restored file deleted during cleanup — moved to `public/styles/`
- **FastAPI `on_event` deprecation**: migrated to lifespan context manager — fixes test isolation
- **Marvin Attack ignore**: added RsaSsaPkcs1v15 SHA256 variant to audit ignores

### Removed
- **Dead CI steps**: Python sidecar startup, smoke test job — coverage absorbed by consolidated workflows
- **Unused `bun-types`**: removed from frontend dependencies

### Security
- **New `cargo audit` workflow**: scheduled weekly + on `Cargo.lock` changes — scans Rust dependency vulnerabilities
- **Frontend deps updated**: resolved 3 security advisories via bumping affected packages

---

## [0.13.2] - 2026-05-12

### Changed
- **install.sh**: `cp .env.example .env` → `mv` so only `.env` remains after configuration
- **install.sh**: README.md no longer copied to scaffolded projects
- **install.sh**: fixed 17 shellcheck warnings (SC2086, SC2016) — quoted split variables, converted `rsync_excludes` string to array, switched sed expressions from single to double quotes for variable expansion
- **scripts/restore.sh**: fixed SC2012 warning — replaced `ls` + `sed` with `find -printf`

### Fixed
- **install.sh**: sed variables `${GITHUB_USER}` and `${PROJECT_NAME}` now correctly expand in generated configs instead of being written literally

---

## [0.13.1] - 2026-05-12

### Fixed
- **Documentation accuracy sweep**: cross-referenced all docs against current codebase — fixed stale `bun test` → `vitest run` refs across 5 files, pinned `:latest` image tags in INFRASTRUCTURE.md, updated version strings in SERVICES.md and ARCHITECTURE.md, fixed DEPLOY.md description in INDEX.md and README.md
- **SETUP.md**: added missing Python sidecar start step and `make dev` tip
- **SECRETS_ROTATION.md**: added macOS `sed -i` compatibility note
- **PULL_REQUEST_TEMPLATE.md**: updated test commands to match current CI
- **MONITORING.md**: corrected alert rules description (now active, not commented out)

### Changed
- **VERSION**: bumped to 0.13.1

---

## [0.13.0] - 2026-05-11

### Security
- **CSRF bypass fix**: `validate_csrf_token("", "")` now returns false — empty tokens rejected
- **Auth tokens switched to HttpOnly cookies**: migrated from localStorage — prevents XSS token theft
- **Nginx runs as non-root**: user `101` in prod compose — reduces container privilege
- **Nginx security headers**: added HSTS, CSP, X-Frame-Options, X-Content-Type-Options, Referrer-Policy, Permissions-Policy
- **Port binding lockdown**: all exporter/metric ports bound to `127.0.0.1` (dev + monitor)
- **Image tag pinning**: all 14 `:latest` tags pinned to specific versions across dev/monitor/prod
- **Redis password required**: dev compose enforces `REDIS_PASSWORD` — consistent with prod
- **Alert rules activated**: `ServiceDown` and `HighLatency` rules uncommented
- **OAuth trigger restricted**: `opencode.yml` checks `author_association` — only OWNER/MEMBER/COLLABORATOR can trigger
- **Blacklist fail-closed option**: new `AUTH_FAIL_OPEN_ON_REDIS_ERROR` env var — defaults to fail-open for backward compat
- **Cookie auth fully implemented**: `cookie_auth_prepare()` + `resolve_cookie_user()` — session cookie parsing, CSRF validation, Redis session lookup

### Fixed
- **`unwrap()`/`expect()` panics**: all non-test panics replaced with `unwrap_or_else` + `process::exit(1)` + `tracing::error!()` in `main.rs`
- **`let _ =` error discard**: all silent discards replaced with `if let Err(e) { tracing::warn!(...) }` — backoff increments, session destroy, blacklist checks
- **DB errors swallowed**: all `sqlx` errors logged via `tracing::error!()` before returning 500
- **Health check rendering deduplicated**: extracted `format_health_value()` and `sidecar_error_json()` — shared between traced/untraced paths
- **`window.fetch` monkey-patch**: removed empty JSON body from `performRefresh()`, fixed silent `catch {}`
- **Monkey-patch type safety**: consolidated `as unknown as typeof fetch` casts into `makeFetch()` helper
- **Health retry UI flash**: no longer resets status dots before re-fetch — preserves current state
- **Auth proxy headers**: forwards `cookie`, `x-trace-id`, `x-forwarded-for` in `[...route].ts`
- **`jsonLog` SSR guard**: only logs on server in dev mode (`typeof window === "undefined" && DEV`)
- **OAuthService per-request reconstruction**: stored in `AuthState.oauth` as `Arc<OAuthService>` — created once at startup
- **`reqwest::Client` per OAuth request**: now stored as field on `OAuthService` — reused across requests
- **HMAC delimiter collision**: uses `json.dumps({...}, sort_keys=True)` instead of pipe-delimited string
- **Python `SHARED_SECRET`**: wrapped in `Settings` class — cached at module level, testable via `settings.shared_secret`
- **Python middleware types**: added `Callable[[Request], Awaitable[Response]]` annotations + docstrings
- **Cookie header `unwrap` calls**: replaced with `.expect("cookie header format is always valid")`

### Changed
- **DB pool default**: increased from 5 to 20 (`DB_MAX_CONNECTIONS` env var)
- **Test runner consolidation**: vitest-only — removed duplicate `bun test` from CI and AGENTS.md
- **Shebangs standardized**: all scripts use `#!/usr/bin/env bash` for portability
- **`install.sh` eval removal**: `eval "$*"` replaced with `"$@"` — eliminates shell injection risk
- **Python sidecar status default**: parse failure defaults to 502 instead of 200
- **`ov-pin` file saved during postinstall**: copy to `docs/DESIGN.md` as redirect to `DOC_STYLE_GUIDE.md`
- **opencode.yml pin restored**: SHA reset to `v1.14.48` (was `v1.14.41`)

### Added
- **Backup/restore scripts**: `scripts/backup.sh` (pg_dump + redis SAVE) and `scripts/restore.sh` (pg_restore + redis reload)
- **Disaster recovery guide**: `docs/DISASTER_RECOVERY.md` — PostgreSQL, Redis, RustFS procedures
- **Secrets rotation guide**: `docs/SECRETS_ROTATION.md` — all 6 secrets with rotation steps
- **TLS certificate guide**: `docs/TLS.md` — renewal flow, monitoring, troubleshooting
- **Documentation style guide**: `docs/DOC_STYLE_GUIDE.md` (renamed from `docs/DESIGN.md`)
- **`.env`/`.env.example` sync**: OAuth sections, RUSTFS vars, `FAIL_OPEN_ON_REDIS_ERROR` — all synced
- **`depends_on` with health checks**: backend/py-api/frontend wait for DB/Redis/storage in prod compose
- **Resource limits**: added to adminer, redis-commander, redis-exporter, postgres-exporter, alertmanager, certbot
- **Health checks**: added to adminer, redis-commander, redis-exporter, postgres-exporter, alertmanager
- **Python dependency caching**: `actions/cache@v4` for `~/.cache/uv` in CI
- **Docker dependabot**: added Docker ecosystem pointing to `/compose` directory
- **Alertmanager receiver**: webhook configured with Slack/PagerDuty templates
- **`.dockerignore` tracked**: removed from `.gitignore`
- **`set -euo pipefail`**: added to `common.sh`, `test.sh`, `logs.sh`
- **`conftest.py` + `__init__.py`**: shared test fixtures for py-api tests
- **Documentation accuracy fixes**: INFRASTRUCTURE.md, CI.md, MONITORING.md, performance-budget.md, ARCHITECTURE.md, DEPLOY.md — all cross-referenced and corrected
- **Grafana/Prometheus versions**: documented as Prometheus v3.3.1 and Grafana 11.2.0

---

## [0.11.1] - 2026-05-09

### Added
- **`REDIS_KEY_PREFIX` env var**: Redis client reads namespace prefix from env with fallback to `"fullstackhex"` — enables multi-tenant deployments sharing a single Redis instance

### Fixed
- **Documentation consistency sweep**: cross-referenced all 15 docs against actual codebase — fixed 30+ inaccuracies across STORAGE.md, SETUP.md, ARCHITECTURE.md, SERVICES.md, AUTH.md, INFRASTRUCTURE.md, CI.md, DEPLOY.md, MONITORING.md, EXAMPLES.md, performance-budget.md, INDEX.md, and README.md

### Removed
- **Root `tests/` directory**: manual-only shell test suite (`tests/e2e.sh`, `tests/deploy/`) — not used by CI, all coverage is in backend/frontend/py-api test suites

### Changed
- **Health stack commands**: AGENTS.md updated — `tsc` → `npx tsc`, `pytest` → `uv run pytest`, shellcheck gets `--source-path=scripts/`

---

## [0.11.0.0] - 2026-05-09

### Added
- **JWT blacklist check**: Redis-backed JTI blacklist in auth middleware — checks `BL_<jti>` before allowing any authenticated request
- **AWS SigV4 presigned URLs**: storage client generates proper `X-Amz-Algorithm`, `X-Amz-Signature`, `X-Amz-Expires=3600` — replaces stub presigned URL
- **Dev scripts**: `scripts/dev.sh`, `scripts/down.sh`, `scripts/logs.sh`, `scripts/test.sh`, `scripts/clean.sh` — standalone scripts with shared `config.sh` for PID_DIR, PYTHON_SOCK, compose vars
- **install.sh self-bootstrapping**: `curl | bash` works without cloning first — script clones repo, copies template, substitutes project name
- **install.sh interactive project name**: prompts for project name when not provided via `$1`
- **QA regression tests**: `auth-error-handling.regression-1.test.ts` — verifies `[object Object]` and `{action}` button text never regress

### Changed
- **Makefile**: stripped from ~470 lines to 40-line dispatcher with 7 targets (`dev`, `down`, `test`, `logs`, `bench`, `status`, `clean`) — everything else delegates to `scripts/*.sh`
- **Scripts refactored**: `config.sh` now exports all shared vars; `status.sh` sources it instead of doing its own PID_DIR; `common.sh` test helpers trimmed (from `test_example.sh` which was deleted)
- **Removed 15 unused scripts**: deploy scripts (blue-green, canary, rollback, verify), setup scripts (install-deps, setup-env, sync-env, validate-env), test demo scripts, baseline profiler

### Fixed
- **XSS in nav**: `Layout.astro` replaced `innerHTML` with `document.createElement`/`appendChild` — guest nav renders `<a href="/login">login</a>` via DOM API
- **AuthForm error display**: no more `[object Object]` — nested `ApiError.message` extracted correctly
- **AuthForm button text**: no more literal `{action}` after form submit — button correctly resets to "Sign in" / "Create account"
- **install.sh**: works with deleted Makefile targets (uvicorn module path fix)

### Security
- **XSS-safe nav rendering**: nav links use DOM API instead of `innerHTML` — prevents XSS if user-controlled data ever enters nav context

---

## [0.10.1.0] - 2026-05-08

### Added
- **Template installer** (`install.sh`): single-command project scaffolding — validates toolchain (Rust, Bun, uv, Docker), copies trimmed template, substitutes project name into configs, installs deps, and initializes git
- **Aggregated health endpoint**: `/health` now returns per-service status keyed by `rust`, `db`, `redis`, `storage`, `python`, `auth` — dashboard shows green dots per service instead of binary up/down

### Changed
- **Folder restructure**: backend crates flattened from `backend/crates/` → `backend/`, `python-sidecar/` → `py-api/` (Python) / `backend/py-sidecar/` (Rust), `nginx/` + `monitoring/` → `compose/`, `e2e/` → `frontend/tests/e2e/`
- **Dependency bumps**: sha2 0.10→0.11, hmac 0.12→0.13, oauth2 4→5, rand 0.8→0.9, reqwest 0.11→0.13, quick-xml 0.37→0.39 — API migration for oauth2 builder pattern, HMAC KeyInit trait, rand RngCore
- **CI workflows**: gitleaks-action and opencode/github hash pins updated to latest
- **Code style**: prettier formatting applied across all frontend sources and tests

### Fixed
- **Error display bug**: login/register forms no longer show `[object Object]` — nested `ApiError.message` extracted correctly
- **Button text regression**: submit button text no longer shows literal `{action}` placeholder after form submit

---

## [0.10.0.0] - 2026-05-07

### Added
- **Dashboard auth-gated page**: SSR auth guard at `/dashboard` — redirects to `/login` if unauthenticated
- **Client-side token refresh**: fetch interceptor in `Layout.astro` — auto-refreshes on 401, retries original request
- **Auth Grafana dashboard panels**: 6 new panels — Custom Auth Request Rate, Auth Error Rate by Type, Auth p50/p99 Latency (custom), Auth Errors Cumulative, OAuth Callbacks by Provider
- **Auth metrics**: auth request count, latency, and error rates tracked — `auth_requests_total`, `auth_latency_seconds`, `auth_errors_total` now available in Grafana
- **S3 multipart integration tests**: 5 wiremock-based tests for init/failure/upload 2 parts + complete/abort/abort nonexistent
- **Storage coverage tests**: 11 wiremock integration tests for upload/download/streaming/delete/list
- **Cache tests**: 5 unit tests + 5 `#[ignore]` integration tests for `cache::cache`, 2 `#[ignore]` for `cache::pubsub`
- **Auth password tests**: 2 tests for empty password round-trip and invalid hash error
- **Auth gating vitest tests**: `auth-form.vitest.ts` (30 tests), `auth-gating.vitest.ts` (dashboard SSR guard + client-side gating + token refresh interceptor)
- **ETag XML escaping**: defensive `quick_xml::escape::escape()` in multipart `CompleteMultipartUpload` XML body
- **`token_refresh_total` counter**: new metric for monitoring token refresh success rates in Grafana
- **Auth latency histogram buckets**: more precise auth latency tracking with custom buckets (1ms–5s)

### Changed
- **Auth form redirect**: login now redirects to `/dashboard` instead of `/`
- **Dashboard nav**: brand link points to `/dashboard` for authenticated users

## [0.9.0.0] - 2026-05-06

### Added
- **Frontend auth UI**: login and register pages with form validation, responsive nav with hamburger menu, theme system with dark/light mode toggle
- **OAuth provider discovery**: dynamic detection of configured OAuth providers — login page shows Google and GitHub buttons only when env vars are set
- **Diagnostic panel**: auto-retry with backoff on degraded services, connectivity outage recovery, and visual status indicators for each service card
- **E2E auth tests**: Bun-based end-to-end test suite in \`frontend/tests/e2e/auth.test.ts\` covering register, login, refresh, logout, protected routes, and error handling
- **Grafana auth dashboard**: \`compose/monitoring/grafana/dashboards/auth.json\` with login success/failure rates, registration activity, token issuance and refresh counts, active sessions
- **Theme vitest tests**: `frontend/tests/vitest/theme.vitest.ts` covering theme toggle, localStorage persistence, and system preference detection
- **CI e2e job**: new GitHub Actions job that starts backend + frontend with real PostgreSQL and Redis, runs the Bun-based e2e suite
- **SQLx offline check**: CI now verifies `cargo sqlx prepare --check` to catch stale offline metadata
- **Socket integration tests**: CI runs `cargo test -- --ignored` for py-api socket integration

### Fixed
- **Cookie auth mode**: added `tracing::warn!` when `AUTH_MODE=cookie` is unsupported by the current configuration — no silent fallback
- **S3 multipart XML parsing**: switched from `serde_xml_rs` to `quick-xml` for reliable parsing of S3 multipart upload responses
- **Refresh token in auth response**: backend now returns `refresh_token` in login and register responses; frontend wired up for auto-refresh
- **CSO supply chain findings**: resolved critical security audit findings including hardcoded credentials, npm token leakage in `.env.example`, and API key exposure in Grafana dashboard configs
- **Shellcheck SC2155**: fixed `local var=$(cmd)` pattern across 4 scripts — `local` declaration and assignment now on separate lines to prevent exit code masking
- **Duplicate email registration**: DB UNIQUE constraint prevents duplicates but error now returns meaningful message instead of generic "Internal server error"

### Changed
- **Environment validation**: `scripts/validate-env.sh` validates `.env` against `.env.example` for missing keys, `CHANGE_ME` placeholders, and shell syntax errors — wired into `make dev`, `make up`, `make watch`
- **Test coverage**: added 22 new tests across auth routes (`register`/`login`/`providers` validation), storage client (`build_object_url` edge cases, multipart XML body), and py-api (`backoff_for_attempt` boundary cases) — coverage improved from 55% to 64%
- **Project documentation**: updated AUTH.md, REDIS.md, STORAGE.md, DEPLOY.md, ARCHITECTURE.md, INDEX.md, EXAMPLES.md, INFRASTRUCTURE.md, MONITORING.md, SERVICES.md, CI.md for v0.9.0.0
- **Makefile DRY**: extracted shared `run-dev` target from near-duplicate `dev`/`watch` targets; replaced `python3` JSON parsing with `grep`/`sed`; added missing `.PHONY` declarations
- **`.env.example` quoting**: `REDIS_SAVE="900 1 300 10 60 10000"` quoted to prevent shell parse errors on `source`

---

## [0.8.0.0] - 2026-05-05

### Added
- **Authentication system** (`crates/auth/`): JWT access tokens with 15-minute expiry, refresh token rotation, OAuth2 login via Google and GitHub, Argon2 password hashing, CSRF token generation, and bearer/cookie dual-mode auth middleware
- **Redis application layer** (`crates/cache/`): connection pooling with `fred`, get/set cache with TTL, pattern invalidation, sliding-window rate limiting via Lua script, pub/sub helpers, and Redis-backed session store
- **S3-compatible object storage** (`crates/storage/`): streaming upload/download (SigV4 signed), presigned URL generation, multipart upload support, list/delete operations — backed by RustFS or any S3-compatible endpoint
- **Deploy safety scripts**: rollback (`make rollback`), blue-green (`make blue-green`), canary (`make canary` with 10% traffic split), canary promote/rollback, and deploy-verify health polling — all with `flock`-based deploy lock
- **Shared error type** (`crates/domain/`): unified `ApiError` enum with consistent HTTP status mapping (401/403/404/429/503) used across auth, cache, storage, and API crates
- **Database migration system**: `sqlx` migrations with `make migrate` / `make migrate-revert` / `make migrate-status` targets, auto-run on API startup
- **Auth health endpoints**: `/health/redis` and `/health/storage` added to the existing health fan-out
- **py-api HMAC verification**: middleware validates `X-Auth-Signature` header on every request using `SIDECAR_SHARED_SECRET` — rejects requests with missing or invalid signatures
- **Nginx configs**: \`compose/nginx/upstream.conf.template\` for blue-green upstream switching and \`compose/nginx/canary.conf\` for \`split_clients\` traffic routing

### Fixed
- **Storage URL safety**: object keys and prefixes are now URL-encoded via `url::Url` — prevents panics from invalid characters and query-parameter injection in list operations
- **Auth error handling**: database errors no longer leak internal details to clients; user enumeration via distinct error messages eliminated
- **Storage download safety**: added 100 MB size limit to prevent OOM from unbounded S3 object downloads
- **Makefile targets**: `make dev` and `make down-dev` now work correctly after signal-handling fixes
- **Auth SQL compatibility**: UUID columns cast to text in queries to avoid type mismatch errors

### Changed
- **Frontend health aggregation**: updated to include Redis and Storage service cards in the dashboard
- **API test suite**: expanded from ~80 to ~140 tests across auth, cache, storage, domain, and py-api
- **Project structure**: `crates/core/` renamed to `crates/domain/` to avoid Rust built-in namespace conflict

---

## [0.7.0.0] - 2026-05-03

### Added
- **Prometheus metrics stack**: `/metrics` endpoint on Rust backend exposes `http_requests_total` counter and `http_request_duration_seconds` histogram with bounded route labels — prevents cardinality explosion from dynamic paths
- **py-api metrics**: `/metrics` endpoint on FastAPI with `python_requests_total` counter and `python_request_duration_seconds` histogram — proxied through Rust backend at `/metrics/python`
- **Database connection pool monitoring**: background task updates `db_pool_connections` gauge every 15 seconds with idle/active counts — abort handle ensures clean shutdown
- **Grafana dashboards**: 5 dashboards for database, infrastructure, overview, py-api, and SLO tracking — auto-provisioned from JSON files
- **Prometheus alerting**: alert rules for service down, high latency, and database issues — commented out by default (opt-in)
- **Docker Compose monitoring stack**: `compose/monitor.yml` with Prometheus, Grafana, Alertmanager, node-exporter, redis-exporter, and postgres-exporter — joins existing Docker network
- **Production Docker Compose**: `compose/prod.yml` with nginx reverse proxy, TLS termination, resource limits, health checks, and all exporters
- **CI pipeline**: GitHub Actions workflow with Rust, Python, frontend, smoke, infra, and security jobs — Docker Buildx with GHA cache for faster builds
- **Graceful shutdown**: SIGTERM/SIGINT handling in Rust backend with connection draining and background task cleanup

### Fixed
- **Prometheus 3.x compatibility**: moved labels from `scrape_config` level into `static_configs` — Prometheus 3.x removed top-level labels
- **Docker network isolation**: added explicit `fullstackhex-network` name so monitoring compose can join it — prevents network creation conflicts
- **Environment variable loading**: added `dotenvy` to automatically load `.env` for `cargo run` — previously required manual export
- **Shell variable expansion**: use literal `DATABASE_URL` values instead of shell vars that don't resolve outside Docker
- **Metrics security**: restrict `/metrics` endpoint to Docker network (172.20.0.0/16) in nginx config — prevents external access to internal metrics
- **Postgres exporter safety**: use individual `DATA_SOURCE_USER`/`DATA_SOURCE_PASS` vars instead of `DATA_SOURCE_NAME` string — avoids shell injection if password contains special chars
- **Deploy script**: `chmod .env` on remote, try HTTPS then fall back to `-k` for health check

### Changed
- **py-api metrics recording**: added `prometheus-client` dependency with structured metric labels
- **CI caching**: Docker Buildx with GitHub Actions cache for Rust builds — faster CI runs

## [0.6.0.0] - 2026-05-02

### Added
- **Structured JSON logging** across all three languages: Rust (`tracing-subscriber` JSON layer), Python (`JsonFormatter` on stderr), and TypeScript (`jsonLog()` wrapper on stdout) — every log line is a JSON object with `timestamp`, `level`, `target`, and `message` fields
- **trace_id propagation** end-to-end: frontend generates UUIDv7 per poll cycle, Rust forwards `x-trace-id` header to py-api, Python extracts and logs it in both health handler and middleware trace — developers can trace a single dashboard refresh across all three services
- **`make dev` DX chain**: before starting services, `check-env` validates `.env`, `check-prereqs` verifies `bun`/`uv`/`cargo`/`docker` are installed, `preflight` detects port/socket conflicts and cleans up stale sockets, `verify-health` polls health endpoints every 1s for up to 30s — all three must be OK before the dashboard URL is printed
- **Cleanup trap**: SIGINT/SIGTERM in `make dev`/`make watch` triggers `make down-dev` via PID_FILE, killing all child processes and Docker containers
- **Socket CI support**: py-api starts as a CI background step; socket integration tests run via `make test-socket-ci`
- **Dashboard vitest tests** (jsdom): 13 tests covering initial loading state, all-green, mixed degradation, all-red, and CSS class transitions — mirrors the inline `setStatus()`/`setDetail()` logic from `index.astro`
- **`docs/logging-conventions.md`**: schema documentation for the structured log format across all three languages

### Changed
- **Rust main.rs** switched from `println!` to structured JSON tracing (`tracing-subscriber` with `.json()` layer)
- **py-api** logging rewritten: `JsonFormatter` replaces uvicorn handlers, `trace_id_middleware` logs every HTTP request with method, path, status, duration, and trace_id
- **Frontend `aggregateHealth()`** now emits structured JSON logs with per-endpoint status and a summary line with `duration_ms`
- **`make watch`** updated with the same DX chain as `make dev`

### Fixed
- Python `JsonFormatter` timestamp rendered `%f` literally instead of microseconds (`logging.Formatter.formatTime()` delegates to `time.strftime()` which doesn't support `%f`)
- Review findings: trace_id continuity in health endpoints, PID tracking for dev processes, logging hardening across layers

---

## [0.5.0.0] - 2026-05-02

### Added
- **Parallel health checks** in the frontend dashboard: three health endpoints are now fetched simultaneously with `Promise.allSettled` instead of sequentially, cutting worst-case load time from ~15s to ~5s
- **`make watch` target** for hot-reload Rust development: starts all services with `cargo watch` so backend changes recompile automatically
- **`make logs-python` target** documenting where to find py-api logs (stdout of the dev/watch terminal)
- **Log locations table** in `docs/SERVICES.md` mapping each service to its log output
- **Gitleaks custom rules** for project-specific secret patterns (RustFS key, PostgreSQL/Redis/Grafana passwords)

### Changed
- **DRY dev/watch startup** with `START_DEPS` macro: PostgreSQL readiness polling with configurable retries and timeout before starting consumers
- **Frontend deps bumped**: Astro 6.1.9 → 6.2.1

### Fixed
- **Non-root USER** added to all three production Dockerfiles (frontend, Python, Rust)
- **Cargo.lock** removed from `.gitignore` and committed (binary app, not a library crate)
- **Spurious Python 3.14 setup** removed from non-Python CI jobs (frontend and Rust lanes)
- **Script consistency sweep**: removed `CHANGE_ME` password defaults, unified socket paths, fixed test-mode hooks

## [0.4.0.0] - 2026-05-01

### Added
- **Cache-Control headers** on all health endpoints: `no-cache, no-store` prevents stale dashboard indicators
- **Actionable fix suggestions** in every health error response: `fix` field tells the developer exactly what command to run
- **Response size limit** on Unix socket reads (1 MiB): prevents memory exhaustion from a runaway sidecar
- **Socket path getter** (`PythonSidecar::socket_path()`): error messages reference the actual configured path, not a hardcoded one

### Changed
- **Default socket path** standardized to `/tmp/fullstackhex-python.sock`
- **DB connection errors** now include the original `sqlx::Error` detail for faster diagnosis
- **py-api retries** capped at 10 to prevent multi-hour backoff from misconfigured env vars

### Fixed
- Response size boundary check off-by-one: exactly-1-MiB responses are no longer rejected
- `no_cache()` header construction uses infallible `from_static` instead of `.unwrap()`

---

## [0.3.1.0] - 2026-05-01

### Changed
- **Health endpoints now use real connections**: `/health/db` runs `SELECT 1` against PostgreSQL instead of checking `DATABASE_URL` is set; `/health/python` makes an HTTP/1.1 request over the Unix socket instead of checking file existence

### Added
- **PythonSidecar client** (`backend/crates/python-sidecar`): Unix-socket HTTP/1.1 transport with retry/backoff, per-request timeout, and a 5-variant error enum
- **`make dev` and `make down-dev`**: one-command full-stack orchestration (compose + py-api + Rust backend + Astro frontend)
- **`.env` wired into Makefile**: all compose targets read `--env-file .env`

### Fixed
- Dashboard no longer shows stale Python error messages after the sidecar recovers
- PostgreSQL data persists correctly across container restarts (Alpine volume path fixed)
- py-api connection retries no longer risk overflow under repeated failures

### Removed
- Dead stub code in `py-api` and `db` crates

---

## [0.3.0] - 2026-04-30

### Added
- **Axum HTTP router** (`backend/crates/api/src/lib.rs`): exports `router()` with three health endpoints — `/health`, `/health/db`, `/health/python` — all returning structured JSON
- **`/health`**: returns `{status, service, version}` — always 200
- **`/health/db`**: returns `{status: "ok"}` when `DATABASE_URL` is set, `{status: "error", error: …}` otherwise
- **`/health/python`**: returns `{status: "ok"}` when the Unix socket at `PYTHON_SIDECAR_SOCKET` exists, `{status: "unavailable", error: …}` otherwise
- **Real axum integration tests** (`tests/integration_health_route.rs`): 10 in-process HTTP tests replacing previous stubs; cover 200 responses, JSON shape, Content-Type, env-driven status branches, and 404 for unknown routes
- **`serial_test` v3**: workspace dev-dependency; env-mutating integration tests annotated with `#[serial]` to prevent tokio async concurrency from racing on `DATABASE_URL` / `PYTHON_SIDECAR_SOCKET`
- **`backend/.cargo/config.toml`**: sets `test-threads = 1` as a belt-and-suspenders guard when running integration tests directly via `cargo test -p api`
- **Frontend health aggregator** (`frontend/src/pages/api/health.ts`): server-side Astro API route that calls Rust backend `/health`; dashboard (`index.astro`) now fetches via `/api/health` instead of hitting the backend directly

### Fixed
- Env-var race in `health_db_error_when_no_database_url` test: `tokio::test` tasks interleaved despite `test-threads=1`; resolved with `#[serial]` mutex

---

## [0.2.0] - 2026-04-30

### Added
- **OpenCode GitHub Action** (`opencode.yml`): trigger AI-assisted responses to issue and PR comments via `/oc` or `/opencode` mentions
- **Bash test framework** (`scripts/test/helpers.sh`): reusable test scaffolding with `run_test`, `test_setup`/`test_teardown`, mock helpers (`mock_command`, `mock_network_calls`, `mock_read_file`, `mock_write_file`), and assertion utilities (`assert_equals`, `assert_contains`, `assert_exit_code`, `assert_file_exists`, `assert_command_exists`)
- **Test example suite** (`scripts/test_example.sh`): 13 passing tests demonstrating the test framework against `common.sh` utilities
- **Health check script** (`scripts/verify-health.sh`): checks Rust backend, frontend, PostgreSQL, and Redis reachability with configurable timeout and verbose mode
- **`make check-env` target**: validates `.env` exists and has no `CHANGE_ME` placeholders; `make up` now runs this automatically before starting services
- **`AGENTS.md`**: agent instructions with dev start order, test commands, and code quality rules
- **Dry-run support** for `setup-env.sh` and `install-deps.sh`: `--dry-run` flag prevents any filesystem mutations
- **`mock_network_calls`** helper in `common.sh` for stubbing HTTP calls in tests

### Changed
- **CI bootstrap condition**: all three jobs now check all generated dirs (`backend/`, `py-api/`, `frontend/`) before running `install.sh`, preventing silent failures when any directory is missing
- **CI actions upgraded**: `actions/checkout@v6`, `actions/setup-python@v6`, `actions/cache@v5`, `astral-sh/setup-uv@v8`
- **Socket path default** changed to `~/.fullstackhex/sockets/py-api.sock` (user-isolated); production path documented in `.env.example`
- **Benchmark system simplified** to use Apache Bench only; removed Go dependency and redundant `benchmark.sh`
- **`scripts/config.sh`** password defaults changed from `CHANGE_ME` to empty string (credentials now enforced via `make check-env` / `.env`)
- **Secrets baseline** moved from `.secrets.baseline` to `.github/.secrets.baseline`; `gitleaks.toml` and `detect-secrets` config updated to match
- **Architecture docs** updated to reflect `PythonSidecar` API change (no longer spawns the process; connects to a running sidecar via Unix socket)
- **`.gitignore`** updated: added `.mcp.json`, `.backup/`, `.performance/` output dirs; removed \`compose/monitoring/\` (now tracked)

### Fixed
- `make help` `@echo` lines using spaces instead of tabs (caused `missing separator` errors)
- `Dockerfile.rust` missing `main.rs` stub (caused linker error during dependency caching)
- Docker builder image bumped to Rust 1.95 (current stable for edition 2024)
- `detect-secrets-hook` no longer scans its own baseline file (self-referential false positive)
- `gitleaks` config path corrected to `.github/gitleaks.toml`
- Various `bench.sh` undefined variable and JSON output bugs
- `setup-rust.sh` `--skip-build` flag and edition handling

---

## [0.1.0] - 2026-04-26

### Added
- Initial open source release of FullStackHex
- Rust backend (Axum + Tokio) serving HTTP API on port 8001
- py-api (FastAPI + uvicorn) communicating via Unix domain socket
- Astro + Bun frontend on port 4321
- Docker Compose development stack: PostgreSQL 18, Redis 8, RustFS (S3-compatible)
- Multi-stage Dockerfiles for Rust backend, py-api, and Astro frontend
- Production Docker Compose with resource limits, no optional tooling, Nginx service
- Nginx reverse proxy with TLS termination, security headers, and HTTP→HTTPS redirect
- GitHub Actions CI pipeline: `cargo fmt`/`clippy`/`test`, `ruff`/`pytest`, `bun lint`/`bun test`/`bun build`
- `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `SECURITY.md`, issue templates, and PR template
- `.env.example` with all required environment variables documented

[0.1.0]: https://github.com/cevor/fullstackhex/releases/tag/v0.1.0
