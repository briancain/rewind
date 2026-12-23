//! This Region's trending result, held in memory and refreshed in the background, so a request
//! never waits on DynamoDB. The nightly job (analytics-ingest `trending`) writes one item per
//! Region; this reads only its own Region's.
//!
//! An absent item or an old one is normal (a new Region, a quiet week): the rail just has fewer
//! trending candidates. Only failing reads count as degraded: none has succeeded for
//! `STALE_AFTER`, or none has succeeded since start and one has failed.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_sdk_dynamodb::types::AttributeValue;
use aws_sdk_dynamodb::Client;

/// How often each pod rereads the item, plus up to `REFRESH_JITTER`.
pub const REFRESH_EVERY: Duration = Duration::from_secs(600);
pub const REFRESH_JITTER: Duration = Duration::from_secs(60);
/// Bound on one read, retries included.
pub const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// No successful read for this long marks answers degraded (one missed nightly run plus retries).
pub const STALE_AFTER: Duration = Duration::from_secs(26 * 3600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    Ok,
    Absent,
    Error,
}

impl Refresh {
    pub fn label(self) -> &'static str {
        match self {
            Refresh::Ok => "ok",
            Refresh::Absent => "absent",
            Refresh::Error => "error",
        }
    }
}

#[derive(Default)]
struct Snapshot {
    ids: Arc<Vec<String>>,
    last_ok: Option<Instant>,
    failed: bool,
}

#[derive(Default)]
pub struct Trending {
    inner: RwLock<Snapshot>,
}

impl Trending {
    /// The current ranked ids (empty before the first successful read or when there is no item).
    pub fn ids(&self) -> Arc<Vec<String>> {
        self.read().ids.clone()
    }

    /// True when reads are failing (see the module comment).
    pub fn degraded(&self, now: Instant) -> bool {
        let s = self.read();
        match s.last_ok {
            Some(t) => now.saturating_duration_since(t) > STALE_AFTER,
            None => s.failed,
        }
    }

    /// Record one read's outcome. `ids` is used only for `Refresh::Ok`. An absent item clears the
    /// list; an error keeps the last good one.
    pub fn apply(&self, result: Refresh, ids: Vec<String>, now: Instant) {
        let mut s = self.inner.write().unwrap_or_else(|e| e.into_inner());
        match result {
            Refresh::Ok => {
                s.ids = Arc::new(ids);
                s.last_ok = Some(now);
            }
            Refresh::Absent => {
                s.ids = Arc::new(Vec::new());
                s.last_ok = Some(now);
            }
            Refresh::Error => s.failed = true,
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Snapshot> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Read the item once and apply the result.
    pub async fn refresh(&self, db: &Client, table: &str, region: &str) -> Refresh {
        let read = db
            .get_item()
            .table_name(table)
            .key("region", AttributeValue::S(region.to_string()))
            .send();
        let (result, ids) = match tokio::time::timeout(READ_TIMEOUT, read).await {
            Ok(Ok(out)) => match out.item {
                Some(item) => {
                    if let Some(at) = computed_at(&item) {
                        shared::metrics::set_recommendations_trending_computed_at(at);
                    }
                    (Refresh::Ok, ranked_ids(&item))
                }
                None => (Refresh::Absent, Vec::new()),
            },
            Ok(Err(e)) => {
                tracing::warn!(error = %aws_sdk_dynamodb::Error::from(e), "trending read failed");
                (Refresh::Error, Vec::new())
            }
            Err(_) => {
                tracing::warn!("trending read timed out");
                (Refresh::Error, Vec::new())
            }
        };
        if result != Refresh::Error {
            shared::metrics::set_recommendations_trending_last_read(SystemTime::now());
        }
        shared::metrics::record_recommendations_trending_refresh(result.label());
        self.apply(result, ids, Instant::now());
        result
    }

    /// Reread every `REFRESH_EVERY` plus jitter, forever.
    pub fn spawn_refresh(self: Arc<Self>, db: Client, table: String, region: String) {
        tokio::spawn(async move {
            loop {
                let jitter = rand::random::<u64>() % (REFRESH_JITTER.as_millis() as u64 + 1);
                tokio::time::sleep(REFRESH_EVERY + Duration::from_millis(jitter)).await;
                self.refresh(&db, &table, &region).await;
            }
        });
    }
}

/// The item's `videos` list in rank order.
pub fn ranked_ids(item: &HashMap<String, AttributeValue>) -> Vec<String> {
    item.get("videos")
        .and_then(|v| v.as_l().ok())
        .map(|list| {
            list.iter()
                .filter_map(|e| e.as_m().ok())
                .filter_map(|m| m.get("video_id").and_then(|v| v.as_s().ok()).cloned())
                .collect()
        })
        .unwrap_or_default()
}

fn computed_at(item: &HashMap<String, AttributeValue>) -> Option<SystemTime> {
    let raw = item.get("computed_at")?.as_s().ok()?;
    let at = chrono::DateTime::parse_from_rfc3339(raw).ok()?;
    let secs = u64::try_from(at.timestamp()).ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> AttributeValue {
        AttributeValue::M(HashMap::from([
            ("video_id".to_string(), AttributeValue::S(id.into())),
            ("views".to_string(), AttributeValue::N("9".into())),
        ]))
    }

    #[test]
    fn reads_ids_in_rank_order() {
        let item = HashMap::from([(
            "videos".to_string(),
            AttributeValue::L(vec![
                entry("b"),
                entry("a"),
                AttributeValue::S("junk".into()),
            ]),
        )]);
        assert_eq!(ranked_ids(&item), ["b", "a"]);
        assert!(ranked_ids(&HashMap::new()).is_empty());
    }

    #[test]
    fn reads_computed_at() {
        let item = HashMap::from([(
            "computed_at".to_string(),
            AttributeValue::S("2026-12-22T01:30:00Z".into()),
        )]);
        let at = computed_at(&item).unwrap();
        assert_eq!(
            at.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            1_797_903_000
        );
    }

    #[test]
    fn degraded_only_when_reads_fail() {
        let t = Trending::default();
        let start = Instant::now();
        assert!(!t.degraded(start), "nothing read yet and nothing failed");

        t.apply(Refresh::Error, vec![], start);
        assert!(t.degraded(start), "failed before any success");

        t.apply(Refresh::Absent, vec![], start);
        assert!(!t.degraded(start), "an absent item is normal");
        assert!(t.ids().is_empty());

        t.apply(Refresh::Ok, vec!["a".into()], start);
        t.apply(Refresh::Error, vec![], start + Duration::from_secs(60));
        assert!(
            !t.degraded(start + Duration::from_secs(60)),
            "a held copy is fine"
        );
        assert_eq!(*t.ids(), ["a"], "an error keeps the last good list");
        assert!(t.degraded(start + STALE_AFTER + Duration::from_secs(1)));
    }
}
