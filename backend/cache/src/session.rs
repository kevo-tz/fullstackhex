//! Redis-backed session store.
//!
//! Sessions are stored in Redis with configurable TTL.
//! No PostgreSQL sessions table — Redis is the sole session store.

use super::{CacheError, RedisClient};
use fred::interfaces::LuaInterface;
use fred::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// In-process cache of session lookups keyed by session ID.
///
/// Bounded to [`MAX_SESSION_CACHE_ENTRIES`]; Redis remains the source of
/// truth, and entries are invalidated when sessions are destroyed.
static SESSION_CACHE: OnceLock<Mutex<HashMap<String, (Instant, Session)>>> = OnceLock::new();

/// Hard cap on the in-process session cache to bound memory.
const MAX_SESSION_CACHE_ENTRIES: usize = 100_000;

/// Longest time a session stays in the in-process cache before a Redis refetch.
///
/// Also the longest time a session destroyed by *another* backend instance
/// keeps working here, so keep it short.
const SESSION_CACHE_TTL: Duration = Duration::from_secs(30);

/// Bumped whenever sessions are destroyed. A lookup that read Redis before a
/// destroy must not put the dead session back into the cache afterwards.
static SESSION_CACHE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Look up a session in the in-process cache.
///
/// Returns `Some(session)` when present and unexpired, `None` when absent
/// or expired (stale entries are removed).
fn session_cache_get(session_id: &str) -> Option<Session> {
    let cache = SESSION_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut map) = cache.lock() else {
        return None;
    };
    match map.get(session_id) {
        Some((expiry, session)) if *expiry > Instant::now() => Some(session.clone()),
        Some(_) => {
            map.remove(session_id);
            None
        }
        None => None,
    }
}

/// Store a session in the in-process cache for `ttl`, unless a session was
/// destroyed since `epoch` was read.
fn session_cache_put(session_id: &str, session: &Session, ttl: Duration, epoch: u64) {
    let cache = SESSION_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut map) = cache.lock() else {
        return;
    };
    // Checked under the lock: destroys bump the epoch before they take it.
    if SESSION_CACHE_EPOCH.load(Ordering::SeqCst) != epoch {
        return;
    }
    if map.len() >= MAX_SESSION_CACHE_ENTRIES {
        map.clear();
    }
    map.insert(
        session_id.to_string(),
        (Instant::now() + ttl, session.clone()),
    );
}

/// Drop every cached session `dead` matches. Call after Redis was updated.
fn session_cache_evict(dead: impl Fn(&str, &Session) -> bool) {
    SESSION_CACHE_EPOCH.fetch_add(1, Ordering::SeqCst);
    let Some(cache) = SESSION_CACHE.get() else {
        return;
    };
    if let Ok(mut map) = cache.lock() {
        map.retain(|id, (_, session)| !dead(id, session));
    }
}

/// Session data stored in Redis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub user_id: String,
    pub email: String,
    pub name: Option<String>,
    pub provider: String,
    pub created_at: u64,
}

impl RedisClient {
    /// Create a new session and return the session ID.
    ///
    /// Uses a Lua script to atomically SET the session JSON, SADD to the
    /// user→sessions set, and EXPIRE both keys in a single round-trip. IDs of
    /// sessions that have expired are dropped from the set, which otherwise
    /// never shrinks for a user who keeps signing in.
    pub async fn session_create(
        &self,
        session: &Session,
        ttl: Duration,
    ) -> Result<String, CacheError> {
        let session_id = uuid::Uuid::new_v4().to_string();
        let key = self.make_key("session", &session_id);
        let user_key = self.make_key("user_sessions", &session.user_id);
        let json = serde_json::to_string(session)
            .map_err(|e| CacheError::SerializationFailed(e.to_string()))?;

        // KEYS[1] = session:<id>, KEYS[2] = user_sessions:<uid>
        // ARGV[1] = session JSON, ARGV[2] = session_id, ARGV[3] = TTL seconds,
        // ARGV[4] = session key prefix
        let script = r#"
            for _, id in ipairs(redis.call('SMEMBERS', KEYS[2])) do
                if redis.call('EXISTS', ARGV[4] .. id) == 0 then
                    redis.call('SREM', KEYS[2], id)
                end
            end
            redis.call('SET', KEYS[1], ARGV[1], 'EX', ARGV[3])
            redis.call('SADD', KEYS[2], ARGV[2])
            redis.call('EXPIRE', KEYS[2], ARGV[3])
            return ARGV[2]
        "#;

        self.client
            .eval(
                script,
                vec![key, user_key],
                vec![
                    json,
                    session_id.clone(),
                    ttl.as_secs().to_string(),
                    self.make_key("session", ""),
                ],
            )
            .await
            .map_err(CacheError::CommandFailed)
    }

    /// Destroy all sessions for a user (password reset, account deletion).
    ///
    /// One Lua script reads the user's session set and deletes the sessions and
    /// the set, so a session created meanwhile is either destroyed too or kept
    /// together with its entry in a new set. Best-effort: logs a warning on
    /// failure, because the caller's own change has already succeeded.
    pub async fn session_destroy_all_for_user(&self, user_id: &str) {
        // KEYS[1] = user_sessions:<uid>, ARGV[1] = session key prefix
        let script = r#"
            local ids = redis.call('SMEMBERS', KEYS[1])
            for _, id in ipairs(ids) do
                redis.call('DEL', ARGV[1] .. id)
            end
            redis.call('DEL', KEYS[1])
            return #ids
        "#;
        let result: Result<i64, _> = self
            .client
            .eval(
                script,
                vec![self.make_key("user_sessions", user_id)],
                vec![self.make_key("session", "")],
            )
            .await;
        if let Err(e) = result {
            tracing::warn!(user_id, error = %e, "failed to destroy the user's sessions");
        }
        session_cache_evict(|_, session| session.user_id == user_id);
    }

    /// Get a session by ID.
    pub async fn session_get(&self, session_id: &str) -> Result<Session, CacheError> {
        if let Some(session) = session_cache_get(session_id) {
            return Ok(session);
        }

        let epoch = SESSION_CACHE_EPOCH.load(Ordering::SeqCst);
        // The remaining TTL comes along, so the in-process copy never outlives
        // the session itself.
        let script = r#"
            local json = redis.call('GET', KEYS[1])
            if json then
                return {json, tostring(redis.call('PTTL', KEYS[1]))}
            end
            return {}
        "#;
        let result: Vec<String> = self
            .client
            .eval(
                script,
                vec![self.make_key("session", session_id)],
                Vec::<String>::new(),
            )
            .await
            .map_err(CacheError::CommandFailed)?;

        let [json, ttl_ms] = result.as_slice() else {
            return Err(CacheError::SessionNotFound);
        };
        let session: Session = serde_json::from_str(json)
            .map_err(|e| CacheError::SerializationFailed(e.to_string()))?;
        // A negative PTTL (no expiry) does not parse as u64: use the cap.
        let ttl = ttl_ms
            .parse()
            .map_or(SESSION_CACHE_TTL, Duration::from_millis)
            .min(SESSION_CACHE_TTL);
        session_cache_put(session_id, &session, ttl, epoch);
        Ok(session)
    }

    /// Destroy a session (logout).
    ///
    /// Also removes the session ID from the user→sessions set if the session
    /// can be read (best-effort — the session may already be expired).
    ///
    /// Uses a single Lua script to atomically read the session (to find the
    /// owning user), SREM the session ID from the user→sessions set, and DEL
    /// the session key in one round-trip.
    pub async fn session_destroy(&self, session_id: &str) -> Result<(), CacheError> {
        let key = self.make_key("session", session_id);
        // Prefix shared by all user→sessions keys; full key built in the script
        // after the user_id is decoded from the session JSON.
        let user_prefix = format!("{}:user_sessions", self.key_prefix);

        // KEYS[1] = session:<id>
        // ARGV[1] = session_id, ARGV[2] = user_sessions key prefix
        let script = r#"
            local json = redis.call('GET', KEYS[1])
            if json then
                local ok, session = pcall(cjson.decode, json)
                if ok and session['user_id'] then
                    redis.call('SREM', ARGV[2] .. ':' .. session['user_id'], ARGV[1])
                end
            end
            redis.call('DEL', KEYS[1])
            return 1
        "#;

        let _: i64 = self
            .client
            .eval(script, vec![key], vec![session_id.to_string(), user_prefix])
            .await
            .map_err(CacheError::CommandFailed)?;
        session_cache_evict(|id, _| id == session_id);
        Ok(())
    }

    /// Refresh a session TTL without changing data.
    pub async fn session_refresh(&self, session_id: &str, ttl: Duration) -> Result<(), CacheError> {
        let key = self.make_key("session", session_id);
        self.client
            .expire::<(), _>(&key, ttl.as_secs() as i64, None)
            .await
            .map_err(CacheError::CommandFailed)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_serializes_to_json() {
        let session = Session {
            user_id: "user-123".to_string(),
            email: "test@example.com".to_string(),
            name: Some("Test User".to_string()),
            provider: "local".to_string(),
            created_at: 1_700_000_000,
        };

        let json = serde_json::to_string(&session).unwrap();
        assert!(json.contains("user-123"));
        assert!(json.contains("test@example.com"));
        assert!(json.contains("Test User"));
        assert!(json.contains("local"));
    }

    #[test]
    fn session_deserializes_from_json() {
        let json = r#"{"user_id":"user-456","email":"anon@example.com","name":null,"provider":"google","created_at":1700000001}"#;
        let session: Session = serde_json::from_str(json).unwrap();

        assert_eq!(session.user_id, "user-456");
        assert_eq!(session.email, "anon@example.com");
        assert_eq!(session.name, None);
        assert_eq!(session.provider, "google");
        assert_eq!(session.created_at, 1_700_000_001);
    }

    #[test]
    fn session_roundtrip_json() {
        let original = Session {
            user_id: "user-789".to_string(),
            email: "round@example.com".to_string(),
            name: None,
            provider: "github".to_string(),
            created_at: 1_700_000_002,
        };

        let json = serde_json::to_string(&original).unwrap();
        let deserialized: Session = serde_json::from_str(&json).unwrap();

        assert_eq!(original.user_id, deserialized.user_id);
        assert_eq!(original.email, deserialized.email);
        assert_eq!(original.name, deserialized.name);
        assert_eq!(original.provider, deserialized.provider);
        assert_eq!(original.created_at, deserialized.created_at);
    }

    async fn redis() -> Option<RedisClient> {
        use super::super::test_util::{TEST_NAMESPACE, require_redis_url, test_client};
        test_client(&require_redis_url(), TEST_NAMESPACE).await
    }

    fn session_for(user_id: &str) -> Session {
        Session {
            user_id: user_id.to_string(),
            email: "s@example.com".to_string(),
            name: None,
            provider: "local".to_string(),
            created_at: 1_700_000_000,
        }
    }

    #[tokio::test]
    async fn integration_cached_session_ends_with_its_ttl() {
        let Some(client) = redis().await else { return };
        let user = uuid::Uuid::new_v4().to_string();
        let id = client
            .session_create(&session_for(&user), Duration::from_secs(1))
            .await
            .unwrap();
        client.session_get(&id).await.unwrap(); // now cached in-process
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(matches!(
            client.session_get(&id).await,
            Err(CacheError::SessionNotFound)
        ));
    }

    #[tokio::test]
    async fn integration_destroy_all_reaches_every_session_of_the_user_only() {
        let Some(client) = redis().await else { return };
        let (user, other) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        let ttl = Duration::from_secs(60);
        let a = client.session_create(&session_for(&user), ttl).await;
        let b = client.session_create(&session_for(&user), ttl).await;
        let kept = client.session_create(&session_for(&other), ttl).await;
        let (a, b, kept) = (a.unwrap(), b.unwrap(), kept.unwrap());
        client.session_get(&a).await.unwrap();
        client.session_destroy_all_for_user(&user).await;
        assert!(client.session_get(&a).await.is_err());
        assert!(client.session_get(&b).await.is_err());
        assert!(client.session_get(&kept).await.is_ok());
        // No sessions left: must be a quiet no-op.
        client.session_destroy_all_for_user(&user).await;
    }

    #[tokio::test]
    async fn integration_expired_sessions_leave_the_user_set() {
        let Some(client) = redis().await else { return };
        let user = uuid::Uuid::new_v4().to_string();
        client
            .session_create(&session_for(&user), Duration::from_secs(1))
            .await
            .unwrap();
        let live = client
            .session_create(&session_for(&user), Duration::from_secs(60))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let newest = client
            .session_create(&session_for(&user), Duration::from_secs(60))
            .await
            .unwrap();
        let mut ids: Vec<String> = client
            .client
            .smembers(client.make_key("user_sessions", &user))
            .await
            .unwrap();
        ids.sort();
        let mut expected = vec![live, newest];
        expected.sort();
        assert_eq!(ids, expected);
    }

    #[test]
    fn stale_lookup_does_not_resurrect_a_destroyed_session() {
        let id = uuid::Uuid::new_v4().to_string();
        let session = session_for("epoch-user");
        let epoch = SESSION_CACHE_EPOCH.load(Ordering::SeqCst);
        // A logout lands between the lookup's Redis read and its cache write.
        session_cache_evict(|cached, _| cached == id);
        session_cache_put(&id, &session, SESSION_CACHE_TTL, epoch);
        assert!(session_cache_get(&id).is_none());
    }
}
