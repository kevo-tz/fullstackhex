# Redis

Application-layer caching, session store, rate limiting, and pub/sub via Redis.

## Configuration

| Env Var | Default | Description |
|---------|---------|-------------|
| `REDIS_URL` | — | Required. `redis://localhost:6379` |
| `REDIS_SAVE` | `"900 1 300 10 60 10000"` | Redis persistence schedule. Quote the value. |

Redis is optional — when `REDIS_URL` is unset, Redis-dependent features (rate limiting, sessions, caching) are disabled gracefully.

## Key Namespaces

All keys are prefixed to avoid collisions:

| Namespace | Pattern | TTL | Purpose |
|-----------|---------|-----|---------|
| `session` | `session:{id}` | Configurable | User session data. |
| `refresh` | `refresh:{token}` | `JWT_REFRESH_EXPIRY` | Refresh token → user ID and time of issue. |
| `blacklist` | `blacklist:{jti}` | `JWT_EXPIRY` + 120 s | Blacklisted JWT IDs after logout or account deletion. |
| `ratelimit` | `ratelimit:{key}` | Window + 60s | Sliding window rate limit counters. |
| `backoff` | `backoff:{ip}:{endpoint}` | Threshold-based | Brute-force failure counters. |
| `backoff_block` | `backoff_block:{ip}:{endpoint}` | Block length | Present while an IP is blocked. |
| `user_revoked` | `user_revoked:{user_id}` | `JWT_REFRESH_EXPIRY` | Tokens of a login made before this time (Unix ms) are refused. |
| `cache` | `cache:{key}` | Per-call | General-purpose key-value cache. |

## Session Store

Sessions are Redis-only — no PostgreSQL sessions table. Each session is a JSON blob:

```json
{
  "user_id": "...",
  "email": "...",
  "name": "...",
  "provider": "local|google|github",
  "created_at": 1700000000
}
```

Operations:
- `session_create(session, ttl)` — create session (atomic Lua: SET + SADD + EXPIRE in one round-trip), returns session ID.
- `session_get(session_id)` — lookup session.
- `session_destroy(session_id)` — delete session, removes from user→sessions set.
- `session_destroy_all_for_user(user_id)` — batch destroy all sessions for a user (atomic RENAME + SMEMBERS + batch DEL).
- `session_refresh(session_id, ttl)` — extend TTL without changing data.

## Rate Limiting

Sliding window via Redis sorted sets. Each request adds a member with timestamp as score. Old entries cleaned on each check via Lua script (atomic).

## Brute-Force Backoff

Progressive backoff on login failures per IP+endpoint. Uses a Lua script for atomic GET+TTL with stale-key cleanup. Failure counts escalate TTL:
- 5 failures → 60s block
- 10 failures → 5min block
- 20 failures → 30min block

## Token Refresh Atomicity

Refresh token rotation uses a Lua script for atomic GET+DEL — prevents token family leaks under concurrent refresh requests.

## Pub/Sub

`cache/src/pubsub.rs` provides publish/subscribe helpers. A subscriber receives only the messages of its own channel, subscribes again after a lost connection, and skips messages it was too slow to read. Messages sent while it was disconnected are lost.
