//! Rate limiting via Redis sorted sets (sliding window).
//!
//! Uses ZREMRANGEBYSCORE to clean old entries on each check,
//! keeping the sorted set bounded.

use super::{CacheError, RedisClient};
use fred::interfaces::LuaInterface;
use fred::prelude::*;
use fred::types::sorted_sets::ZRange;
use std::time::Duration;

/// Returns the current time as ms since Unix epoch, or 0 if the system clock
/// is before the epoch (never panics).
pub(crate) fn unix_epoch_ms() -> u64 {
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()) as u64
}

/// Rate limit check result.
pub struct RateLimitResult {
    /// Whether the request is allowed.
    pub allowed: bool,
    /// Number of requests remaining in the window.
    pub remaining: u64,
    /// When the rate limit resets (Unix timestamp ms).
    pub reset_at: u64,
}

impl RedisClient {
    /// Check and record a rate limit request.
    ///
    /// Uses a sliding window implemented via Redis sorted sets.
    /// Each request adds a member with the current timestamp as score.
    /// Old entries outside the window are cleaned up on each check.
    ///
    /// - `key`: unique key for this rate limit (e.g., "login:192.168.1.1")
    /// - `window`: time window duration
    /// - `max_requests`: maximum requests allowed in the window
    ///
    /// # Errors
    ///
    /// Returns `CacheError::CommandFailed` on Redis errors.
    pub async fn rate_limit_check(
        &self,
        key: &str,
        window: Duration,
        max_requests: u64,
    ) -> Result<RateLimitResult, CacheError> {
        let full_key = self.make_key("ratelimit", key);
        let now_ms = unix_epoch_ms();
        let window_start = now_ms - window.as_millis() as u64;

        // Lua script: atomic check + add + cleanup
        // KEYS[1] = rate limit key
        // ARGV[1] = window start (ms)
        // ARGV[2] = current time (ms)
        // ARGV[3] = max requests
        // ARGV[4] = member ID (unique per request)
        // ARGV[5] = TTL for the key (seconds)
        // ARGV[6] = window length (ms); the oldest entry leaves after it
        let script = r#"
            redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', ARGV[1])
            local count = redis.call('ZCARD', KEYS[1])
            if count < tonumber(ARGV[3]) then
                redis.call('ZADD', KEYS[1], ARGV[2], ARGV[4])
                redis.call('EXPIRE', KEYS[1], ARGV[5])
                return {1, tonumber(ARGV[3]) - count - 1, 0}
            else
                local reset = redis.call('ZRANGE', KEYS[1], 0, 0, 'WITHSCORES')
                return {0, 0, tonumber(reset[2]) + tonumber(ARGV[6])}
            end
        "#;

        let member_id = uuid::Uuid::new_v4().to_string();
        let ttl_secs = window.as_secs() + 60; // extra buffer for cleanup

        let keys = vec![full_key.clone()];
        let args = vec![
            window_start.to_string(),
            now_ms.to_string(),
            max_requests.to_string(),
            member_id,
            ttl_secs.to_string(),
            window.as_millis().to_string(),
        ];

        let result: Vec<i64> = self
            .client
            .eval(script, keys, args)
            .await
            .map_err(CacheError::CommandFailed)?;

        Ok(RateLimitResult {
            allowed: result[0] == 1,
            remaining: result[1].max(0) as u64,
            reset_at: result[2] as u64,
        })
    }

    /// Get the current rate limit count for a key (without incrementing).
    ///
    /// # Errors
    ///
    /// Returns `CacheError::CommandFailed` on Redis errors.
    pub async fn rate_limit_count(&self, key: &str, window: Duration) -> Result<u64, CacheError> {
        let full_key = self.make_key("ratelimit", key);
        let now_ms = unix_epoch_ms();
        let window_start = now_ms - window.as_millis() as u64;

        // Clean old entries: remove all members with score <= window_start
        self.client
            .zremrangebyscore::<(), _, _, _>(
                &full_key,
                ZRange::from("-inf"),
                ZRange::from(window_start as i64),
            )
            .await
            .map_err(CacheError::CommandFailed)?;

        let count: u64 = self
            .client
            .zcard(&full_key)
            .await
            .map_err(CacheError::CommandFailed)?;

        Ok(count)
    }

    /// Check progressive brute-force backoff.
    ///
    /// Tracks login failures per IP+endpoint. Failure count determines cooldown:
    ///   - 5 failures  → 60s block
    ///   - 10 failures → 5min block
    ///   - 20 failures → 30min block
    ///
    /// Returns an error with the remaining cooldown seconds if the IP is blocked.
    /// Call this BEFORE the rate limit check on login endpoints.
    ///
    /// # Errors
    ///
    /// Returns `CacheError::BackoffBlocked` when the IP is blocked,
    /// or `CacheError::CommandFailed` on Redis errors.
    pub async fn backoff_check(&self, ip: &str, endpoint: &str) -> Result<(), CacheError> {
        // KEYS[1] = failure counter, KEYS[2] = block marker (expires with the block)
        // Returns: {count, block TTL}; the TTL is negative when not blocked.
        let script = r#"
            return {tonumber(redis.call('GET', KEYS[1]) or 0), redis.call('TTL', KEYS[2])}
        "#;

        let result: Vec<i64> = self
            .client
            .eval(
                script,
                self.backoff_keys(ip, endpoint),
                Vec::<String>::new(),
            )
            .await
            .map_err(CacheError::CommandFailed)?;

        let count = result[0].max(0) as u64;
        // TTL rounds down, so a block in its last second reads 0.
        if result[1] >= 0 {
            return Err(CacheError::BackoffBlocked {
                remaining_secs: (result[1] as u64).max(1),
                count,
                label: backoff_params(count).1.to_string(),
            });
        }

        Ok(())
    }

    /// Record a failed login attempt, incrementing the backoff counter.
    ///
    /// Call this AFTER a failed login (wrong password, invalid credentials).
    /// The counter outlives the block it causes by [`BACKOFF_MEMORY_SECS`]:
    /// were they to expire together, the count would restart after every block
    /// and the longer tiers would never be reached.
    ///
    /// # Errors
    ///
    /// Returns `CacheError::CommandFailed` on Redis errors.
    /// Note: this function does NOT return `BackoffBlocked` — use `backoff_check` for that.
    pub async fn backoff_increment(&self, ip: &str, endpoint: &str) -> Result<(), CacheError> {
        // KEYS[1] = failure counter, KEYS[2] = block marker
        // ARGV[1] = extra counter lifetime,
        // ARGV[2..4] = block seconds from 5, 10 and 20 failures
        let script = r#"
            local count = redis.call('INCR', KEYS[1])
            local block = 0
            if count >= 20 then
                block = tonumber(ARGV[4])
            elseif count >= 10 then
                block = tonumber(ARGV[3])
            elseif count >= 5 then
                block = tonumber(ARGV[2])
            end
            redis.call('EXPIRE', KEYS[1], block + tonumber(ARGV[1]))
            if block > 0 then
                redis.call('SET', KEYS[2], '1', 'EX', block)
            end
            return count
        "#;

        let args = vec![
            BACKOFF_MEMORY_SECS.to_string(),
            backoff_params(5).0.to_string(),
            backoff_params(10).0.to_string(),
            backoff_params(20).0.to_string(),
        ];

        let _count: u64 = self
            .client
            .eval(script, self.backoff_keys(ip, endpoint), args)
            .await
            .map_err(CacheError::CommandFailed)?;

        Ok(())
    }

    fn backoff_keys(&self, ip: &str, endpoint: &str) -> Vec<String> {
        let key = format!("{ip}:{endpoint}");
        vec![
            self.make_key("backoff", &key),
            self.make_key("backoff_block", &key),
        ]
    }
}

/// How long failures are remembered after the last one, on top of its block.
const BACKOFF_MEMORY_SECS: u64 = 900;

/// Returns (block_seconds, label) for the given failure count.
pub(crate) fn backoff_params(count: u64) -> (u64, &'static str) {
    if count >= 20 {
        (1800, "30min") // 30 minutes
    } else if count >= 10 {
        (300, "5min") // 5 minutes
    } else if count >= 5 {
        (60, "60s") // 1 minute
    } else {
        (0, "tracking") // counted, never blocked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_below_threshold() {
        assert_eq!(backoff_params(0), (0, "tracking"));
        assert_eq!(backoff_params(4), (0, "tracking"));
    }

    #[test]
    fn backoff_level_1() {
        assert_eq!(backoff_params(5), (60, "60s"));
        assert_eq!(backoff_params(9), (60, "60s"));
    }

    #[test]
    fn backoff_level_2() {
        assert_eq!(backoff_params(10), (300, "5min"));
        assert_eq!(backoff_params(19), (300, "5min"));
    }

    #[test]
    fn backoff_level_3() {
        assert_eq!(backoff_params(20), (1800, "30min"));
        assert_eq!(backoff_params(200), (1800, "30min"));
    }

    async fn redis() -> Option<RedisClient> {
        use super::super::test_util::{TEST_NAMESPACE, require_redis_url, test_client};
        test_client(&require_redis_url(), TEST_NAMESPACE).await
    }

    /// Seconds of block left as `backoff_check` reports them; 0 when not blocked.
    async fn blocked_for(client: &RedisClient, ip: &str) -> u64 {
        match client.backoff_check(ip, "login").await {
            Ok(()) => 0,
            Err(CacheError::BackoffBlocked { remaining_secs, .. }) => remaining_secs,
            Err(e) => panic!("{e}"),
        }
    }

    #[tokio::test]
    async fn integration_backoff_escalates_as_documented() {
        let Some(client) = redis().await else { return };
        let ip = uuid::Uuid::new_v4().to_string();
        for failure in 1..=20u64 {
            client.backoff_increment(&ip, "login").await.unwrap();
            let expected = match failure {
                0..=4 => 0,
                5..=9 => 60,
                10..=19 => 300,
                _ => 1800,
            };
            let actual = blocked_for(&client, &ip).await;
            assert!(
                actual <= expected && actual + 2 >= expected,
                "{failure} failures: blocked {actual}s, expected {expected}s"
            );
        }
    }

    #[tokio::test]
    async fn integration_backoff_count_survives_its_block() {
        let Some(client) = redis().await else { return };
        let ip = uuid::Uuid::new_v4().to_string();
        for _ in 0..9 {
            client.backoff_increment(&ip, "login").await.unwrap();
        }
        // The 60 s block runs out; the next failure is the tenth.
        let block = client.backoff_keys(&ip, "login").remove(1);
        let _: () = client.client.del(block).await.unwrap();
        assert_eq!(blocked_for(&client, &ip).await, 0);
        client.backoff_increment(&ip, "login").await.unwrap();
        assert!(blocked_for(&client, &ip).await > 290);
    }

    #[tokio::test]
    async fn integration_rate_limit_resets_when_the_window_ends() {
        let Some(client) = redis().await else { return };
        let key = uuid::Uuid::new_v4().to_string();
        let window = Duration::from_secs(10);
        let start = unix_epoch_ms();
        assert!(
            client
                .rate_limit_check(&key, window, 1)
                .await
                .unwrap()
                .allowed
        );
        let denied = client.rate_limit_check(&key, window, 1).await.unwrap();
        assert!(!denied.allowed);
        let wait = denied.reset_at - start;
        assert!((10_000..11_000).contains(&wait), "reset after {wait} ms");
    }
}
