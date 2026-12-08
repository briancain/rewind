//! Session lookups for introspection, cached in Valkey.
//!
//! Keys are `session:<sha256 of the token>`, so the cache never holds a usable token. A positive
//! entry lives at most 60 seconds and never past the session's expiry; a negative entry lives
//! 5 seconds, short because a session created a moment ago in the other region may not have
//! replicated yet. Logout and password change delete the entries they invalidate. The cache is
//! regional, so after a logout the other region can still accept the token for up to a minute.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use shared::cache::Cache;
use shared::error::AppError;

use crate::repo;

const POSITIVE_TTL: Duration = Duration::from_secs(60);
const NEGATIVE_TTL: Duration = Duration::from_secs(5);

/// What identity answers about one token (RFC 7662 §2.2). An inactive token carries nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Introspection {
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exp: Option<i64>,
}

impl Introspection {
    pub fn inactive() -> Self {
        Self {
            active: false,
            sub: None,
            exp: None,
        }
    }
}

pub fn cache_key(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("session:{hex}")
}

/// How long an answer may be cached at `now` (unix seconds).
pub fn cache_ttl(answer: &Introspection, now: i64) -> Option<Duration> {
    if !answer.active {
        return Some(NEGATIVE_TTL);
    }
    let left = answer.exp? - now;
    if left <= 0 {
        return None;
    }
    Some(POSITIVE_TTL.min(Duration::from_secs(left as u64)))
}

/// Answer for `token`, from the cache when possible, else from the sessions table.
pub async fn introspect(
    db: &aws_sdk_dynamodb::Client,
    cache: &Cache,
    token: &str,
) -> Result<Introspection, AppError> {
    if token.is_empty() {
        return Ok(Introspection::inactive());
    }
    let key = cache_key(token);
    let now = chrono::Utc::now().timestamp();
    if let Some(hit) = cache.get(&key).await {
        if let Ok(answer) = serde_json::from_str::<Introspection>(&hit) {
            // A cached entry never outlives its session, but check anyway: clocks differ.
            if !answer.active || answer.exp.is_some_and(|exp| exp > now) {
                return Ok(answer);
            }
        }
    }
    let answer = match repo::get_session(db, token).await? {
        Some(session) if session.expires_at > now => Introspection {
            active: true,
            sub: Some(session.user_id),
            exp: Some(session.expires_at),
        },
        _ => Introspection::inactive(),
    };
    if let Some(ttl) = cache_ttl(&answer, now) {
        let value = serde_json::to_string(&answer).map_err(AppError::internal)?;
        cache.set_in_background(&key, &value, ttl);
    }
    Ok(answer)
}

/// Drop cached answers for tokens that were just invalidated.
pub async fn forget(cache: &Cache, tokens: &[String]) {
    let keys: Vec<String> = tokens.iter().map(|t| cache_key(t)).collect();
    if !cache.del(&keys).await {
        tracing::warn!(
            count = keys.len(),
            "couldn't drop invalidated sessions from the cache; they expire within a minute"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active(exp: i64) -> Introspection {
        Introspection {
            active: true,
            sub: Some("u1".to_string()),
            exp: Some(exp),
        }
    }

    #[test]
    fn key_is_a_hash_not_the_token() {
        let key = cache_key("secret-token");
        assert!(key.starts_with("session:"));
        assert!(!key.contains("secret-token"));
        assert_eq!(key.len(), "session:".len() + 64);
        assert_eq!(key, cache_key("secret-token"));
    }

    #[test]
    fn positive_ttl_never_outlives_the_session() {
        assert_eq!(cache_ttl(&active(1_000), 0), Some(POSITIVE_TTL));
        assert_eq!(
            cache_ttl(&active(1_010), 1_000),
            Some(Duration::from_secs(10))
        );
        assert_eq!(cache_ttl(&active(1_000), 1_000), None);
        assert_eq!(cache_ttl(&active(900), 1_000), None);
    }

    #[test]
    fn inactive_answers_are_cached_briefly() {
        assert_eq!(cache_ttl(&Introspection::inactive(), 0), Some(NEGATIVE_TTL));
    }

    #[test]
    fn inactive_answer_serializes_to_active_false_only() {
        assert_eq!(
            serde_json::to_string(&Introspection::inactive()).unwrap(),
            r#"{"active":false}"#
        );
    }
}
