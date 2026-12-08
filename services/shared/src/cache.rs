//! Shared cache client (Valkey, through the chart's HAProxy front end).
//!
//! The cache is a soft dependency: every operation has a short timeout, and any error or timeout
//! is a miss to the caller, never a failed request. A service that sets no `VALKEY_HOST` runs with
//! the cache off, which behaves the same as a cache that is always empty.
//!
//! Clients connect to one fixed address, the HAProxy Service, which always forwards to the current
//! primary and drops its connections when the primary changes. redis-rs's `ConnectionManager` then
//! reconnects on the next command, so a failover costs the commands in flight, not a restart. The
//! apps never hold the Sentinel credential: only HAProxy asks Sentinel where the primary is.
//!
//! Each app logs in as its own ACL user, which may only touch its own key prefix.

use std::time::Duration;

use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::{AsyncCommands, ConnectionAddr, IntoConnectionInfo, RedisConnectionInfo};

use crate::metrics::record_cache;

/// Per-command timeout when `CACHE_TIMEOUT_MS` is unset. Valkey answers in about a millisecond, so
/// a command this slow means it's down or failing over, and the caller should read the source of
/// truth instead. Kept well under the timeouts of the services that call a cached service, so a
/// cache outage plus the fallback read still fits inside them.
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub struct Cache {
    conn: Option<ConnectionManager>,
    timeout: Duration,
}

/// Connection settings, read from the environment by [`Cache::from_env`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub timeout: Duration,
}

impl CacheConfig {
    /// `None` when `VALKEY_HOST` is unset (cache off). Panics on a malformed port or timeout, like
    /// the other startup settings, so a typo fails the rollout instead of silently disabling the
    /// cache.
    pub fn from_env() -> Option<Self> {
        let host = std::env::var("VALKEY_HOST")
            .ok()
            .filter(|h| !h.is_empty())?;
        let port = std::env::var("VALKEY_PORT")
            .map(|v| v.parse().expect("VALKEY_PORT must be a number"))
            .unwrap_or(6379);
        let timeout = std::env::var("CACHE_TIMEOUT_MS")
            .map(|v| Duration::from_millis(v.parse().expect("CACHE_TIMEOUT_MS must be a number")))
            .unwrap_or(DEFAULT_TIMEOUT);
        Some(Self {
            host,
            port,
            username: std::env::var("VALKEY_USERNAME")
                .ok()
                .filter(|v| !v.is_empty()),
            password: std::env::var("VALKEY_PASSWORD")
                .ok()
                .filter(|v| !v.is_empty()),
            timeout,
        })
    }
}

impl Cache {
    /// A cache that is always empty (no `VALKEY_HOST`, and in tests).
    pub fn disabled() -> Self {
        Self {
            conn: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn from_env() -> Self {
        match CacheConfig::from_env() {
            Some(config) => Self::connect(&config),
            None => {
                tracing::warn!("VALKEY_HOST is not set; running with the cache off");
                Self::disabled()
            }
        }
    }

    /// Connects lazily: the service starts even while the cache is down, and the first command
    /// opens the connection.
    pub fn connect(config: &CacheConfig) -> Self {
        let mut redis = RedisConnectionInfo::default().set_skip_set_lib_name();
        if let Some(user) = &config.username {
            redis = redis.set_username(user);
        }
        if let Some(password) = &config.password {
            redis = redis.set_password(password);
        }
        let info = ConnectionAddr::Tcp(config.host.clone(), config.port)
            .into_connection_info()
            .expect("a host and port always make a connection info")
            .set_redis_settings(redis);
        let client = redis::Client::open(info).expect("valid cache connection info");
        // No reconnect retries inside a command: a command that can't get a connection right away
        // is a miss, and the next command tries again.
        let manager_config = ConnectionManagerConfig::new()
            .set_connection_timeout(Some(config.timeout))
            .set_response_timeout(Some(config.timeout))
            .set_number_of_retries(1);
        let conn = ConnectionManager::new_lazy_with_config(client, manager_config)
            .expect("cache connection manager");
        Self {
            conn: Some(conn),
            timeout: config.timeout,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.conn.is_some()
    }

    /// The cached value, or `None` on a miss, an error or a timeout.
    pub async fn get(&self, key: &str) -> Option<String> {
        let mut conn = self.conn.clone()?;
        match tokio::time::timeout(self.timeout, conn.get::<_, Option<String>>(key)).await {
            Ok(Ok(Some(value))) => {
                record_cache("get", "hit");
                Some(value)
            }
            Ok(Ok(None)) => {
                record_cache("get", "miss");
                None
            }
            Ok(Err(e)) => {
                record_cache("get", "error");
                tracing::warn!(error = %e, "cache get failed; treating as a miss");
                None
            }
            Err(_) => {
                record_cache("get", "error");
                tracing::warn!("cache get timed out; treating as a miss");
                None
            }
        }
    }

    /// Store `value` for `ttl` without waiting for it, so a slow or failing cache never adds to
    /// the request that fetched the value.
    pub fn set_in_background(&self, key: &str, value: &str, ttl: Duration) {
        if self.conn.is_none() {
            return;
        }
        let cache = self.clone();
        let (key, value) = (key.to_string(), value.to_string());
        tokio::spawn(async move { cache.set(&key, &value, ttl).await });
    }

    /// Store `value` for `ttl`. Failures are logged and counted, never returned: the caller has
    /// already answered from the source of truth.
    pub async fn set(&self, key: &str, value: &str, ttl: Duration) {
        let Some(mut conn) = self.conn.clone() else {
            return;
        };
        let seconds = ttl.as_secs().max(1);
        // `SET .. EX`, not `SETEX`: the apps' cache users are allowed `set` and nothing else.
        let mut cmd = redis::cmd("SET");
        cmd.arg(key).arg(value).arg("EX").arg(seconds);
        let result = tokio::time::timeout(self.timeout, cmd.query_async::<()>(&mut conn)).await;
        self.finish("set", result);
    }

    /// Delete keys. Returns false if the delete may not have happened, so a caller that must not
    /// leave a stale entry (logout) can say so in its logs.
    pub async fn del(&self, keys: &[String]) -> bool {
        let Some(mut conn) = self.conn.clone() else {
            return true;
        };
        if keys.is_empty() {
            return true;
        }
        let result = tokio::time::timeout(self.timeout, conn.del::<_, ()>(keys)).await;
        self.finish("del", result)
    }

    fn finish(
        &self,
        operation: &'static str,
        result: Result<redis::RedisResult<()>, tokio::time::error::Elapsed>,
    ) -> bool {
        match result {
            Ok(Ok(())) => {
                record_cache(operation, "ok");
                true
            }
            Ok(Err(e)) => {
                record_cache(operation, "error");
                tracing::warn!(operation, error = %e, "cache write failed");
                false
            }
            Err(_) => {
                record_cache(operation, "error");
                tracing::warn!(operation, "cache write timed out");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn clear() {
        for v in [
            "VALKEY_HOST",
            "VALKEY_PORT",
            "VALKEY_USERNAME",
            "VALKEY_PASSWORD",
            "CACHE_TIMEOUT_MS",
        ] {
            std::env::remove_var(v);
        }
    }

    #[test]
    fn no_host_means_cache_off() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        assert!(CacheConfig::from_env().is_none());
        std::env::set_var("VALKEY_HOST", "");
        assert!(CacheConfig::from_env().is_none());
        clear();
    }

    #[test]
    fn reads_every_setting() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        std::env::set_var("VALKEY_HOST", "valkey-haproxy.cache.svc.cluster.local");
        std::env::set_var("VALKEY_PORT", "6380");
        std::env::set_var("VALKEY_USERNAME", "identity");
        std::env::set_var("VALKEY_PASSWORD", "pw");
        std::env::set_var("CACHE_TIMEOUT_MS", "50");
        let config = CacheConfig::from_env().unwrap();
        clear();
        assert_eq!(config.host, "valkey-haproxy.cache.svc.cluster.local");
        assert_eq!(config.port, 6380);
        assert_eq!(config.username.as_deref(), Some("identity"));
        assert_eq!(config.password.as_deref(), Some("pw"));
        assert_eq!(config.timeout, Duration::from_millis(50));
    }

    #[tokio::test]
    async fn a_disabled_cache_always_misses() {
        let cache = Cache::disabled();
        assert!(!cache.is_enabled());
        cache.set("k", "v", Duration::from_secs(5)).await;
        assert_eq!(cache.get("k").await, None);
        assert!(cache.del(&["k".to_string()]).await);
    }

    #[tokio::test]
    async fn an_unreachable_cache_is_a_miss_not_an_error() {
        // Port 1 on loopback refuses connections.
        let cache = Cache::connect(&CacheConfig {
            host: "127.0.0.1".to_string(),
            port: 1,
            username: None,
            password: None,
            timeout: Duration::from_millis(100),
        });
        let started = std::time::Instant::now();
        assert_eq!(cache.get("k").await, None);
        cache.set("k", "v", Duration::from_secs(5)).await;
        assert!(!cache.del(&["k".to_string()]).await);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
