//! The public feed, with each video's channel name (from identity) and view count (from social),
//! cached for 30 seconds.
//!
//! Both lookups are soft: if either fails or is slow, the feed is served without those fields and
//! marked `degraded`, and a degraded feed is never cached, so the next request tries again. Within
//! one pod only one request rebuilds the feed at a time; the others wait for it and read the
//! result from the cache.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::http::Method;
use serde::{Deserialize, Serialize};
use shared::cache::Cache;
use shared::error::AppError;
use shared::metrics::record_client;
use shared::validate::MAX_BATCH_IDS;

use crate::models::Video;
use crate::repo;

pub const FEED_KEY: &str = "feed:public";
const FEED_TTL: Duration = Duration::from_secs(30);
/// Per-call timeout for the identity and social lookups when `ENRICH_TIMEOUT_MS` is unset. Measured
/// p99.9 is 49 ms for `GET /users?ids=` and 73 ms for `GET /stats?ids=` (DESIGN §10.17); the
/// headroom covers a new connection. Running out only degrades the feed, it never fails it.
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FeedVideo {
    #[serde(flatten)]
    pub video: Video,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub channel_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub views: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Feed {
    pub videos: Vec<FeedVideo>,
    /// True when names or view counts are missing because a lookup failed.
    pub degraded: bool,
}

pub struct FeedService {
    http: reqwest::Client,
    identity_url: String,
    social_url: Option<String>,
    cache: Cache,
    rebuild: tokio::sync::Mutex<()>,
}

#[derive(Deserialize)]
struct UserList {
    users: Vec<PublicUser>,
}

#[derive(Deserialize)]
struct PublicUser {
    user_id: String,
    display_name: String,
}

#[derive(Deserialize)]
struct StatsList {
    stats: Vec<Stats>,
}

#[derive(Deserialize)]
struct Stats {
    video_id: String,
    views: u64,
}

impl FeedService {
    pub fn new(
        identity_url: &str,
        social_url: Option<&str>,
        cache: Cache,
        timeout: Duration,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .build()
            .expect("http client");
        Self {
            http,
            identity_url: identity_url.trim_end_matches('/').to_string(),
            social_url: social_url.map(|u| u.trim_end_matches('/').to_string()),
            cache,
            rebuild: tokio::sync::Mutex::new(()),
        }
    }

    /// Reads `IDENTITY_URL` (required), `SOCIAL_URL` (unset: no view counts, feed degraded) and
    /// `ENRICH_TIMEOUT_MS`.
    pub fn from_env(cache: Cache) -> Self {
        let identity = std::env::var("IDENTITY_URL").expect("IDENTITY_URL must be set");
        let social = std::env::var("SOCIAL_URL").ok().filter(|v| !v.is_empty());
        let timeout = std::env::var("ENRICH_TIMEOUT_MS")
            .map(|v| Duration::from_millis(v.parse().expect("ENRICH_TIMEOUT_MS must be a number")))
            .unwrap_or(DEFAULT_TIMEOUT);
        Self::new(&identity, social.as_deref(), cache, timeout)
    }

    /// Drop the cached feed so the next request rebuilds it. False if the delete may have failed.
    pub async fn invalidate(&self) -> bool {
        self.cache.del(&[FEED_KEY.to_string()]).await
    }

    pub async fn feed(&self, db: &aws_sdk_dynamodb::Client) -> Result<Feed, AppError> {
        if !self.cache.is_enabled() {
            return self.build(db).await;
        }
        if let Some(feed) = self.cached().await {
            return Ok(feed);
        }
        let _rebuilding = self.rebuild.lock().await;
        // Another request may have rebuilt it while this one waited.
        if let Some(feed) = self.cached().await {
            return Ok(feed);
        }
        let feed = self.build(db).await?;
        if !feed.degraded {
            if let Ok(value) = serde_json::to_string(&feed) {
                // Awaited, unlike identity's writes: requests queued behind this rebuild read the
                // feed from the cache as soon as they get the lock.
                self.cache.set(FEED_KEY, &value, FEED_TTL).await;
            }
        }
        Ok(feed)
    }

    async fn cached(&self) -> Option<Feed> {
        let hit = self.cache.get(FEED_KEY).await?;
        serde_json::from_str(&hit).ok()
    }

    async fn build(&self, db: &aws_sdk_dynamodb::Client) -> Result<Feed, AppError> {
        let videos = repo::list_feed(db).await?;
        let channel_ids = unique(videos.iter().map(|v| v.channel_id.as_str()));
        let video_ids = unique(videos.iter().map(|v| v.video_id.as_str()));
        let (names, views) = tokio::join!(self.names(&channel_ids), self.views(&video_ids));
        Ok(merge(videos, names, views))
    }

    async fn names(&self, ids: &[String]) -> Option<HashMap<String, String>> {
        let mut names = HashMap::new();
        for group in ids.chunks(MAX_BATCH_IDS) {
            let url = format!("{}/users", self.identity_url);
            let list: UserList = self.get_json("identity", &url, group).await?;
            names.extend(list.users.into_iter().map(|u| (u.user_id, u.display_name)));
        }
        Some(names)
    }

    async fn views(&self, ids: &[String]) -> Option<HashMap<String, u64>> {
        let base = self.social_url.as_ref()?;
        let mut views = HashMap::new();
        for group in ids.chunks(MAX_BATCH_IDS) {
            let url = format!("{base}/stats");
            let list: StatsList = self.get_json("social", &url, group).await?;
            views.extend(list.stats.into_iter().map(|s| (s.video_id, s.views)));
        }
        Some(views)
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        server: &'static str,
        url: &str,
        ids: &[String],
    ) -> Option<T> {
        let started = Instant::now();
        let response = match self
            .http
            .get(url)
            .query(&[("ids", ids.join(","))])
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let kind = if e.is_timeout() {
                    "timeout"
                } else if e.is_connect() {
                    "connect"
                } else {
                    "other"
                };
                record_client(server, &Method::GET, None, Some(kind), started.elapsed());
                tracing::warn!(server, error = %e, "feed lookup failed; serving the feed degraded");
                return None;
            }
        };
        let status = response.status();
        let body = if status.is_success() {
            response.json::<T>().await.ok()
        } else {
            None
        };
        let error_type = body.is_none().then_some("status");
        record_client(
            server,
            &Method::GET,
            Some(status),
            error_type,
            started.elapsed(),
        );
        if body.is_none() {
            tracing::warn!(server, %status, "feed lookup failed; serving the feed degraded");
        }
        body
    }
}

fn unique<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    ids.filter(|id| !id.is_empty() && seen.insert(*id))
        .map(str::to_string)
        .collect()
}

/// Attach names and views. A video whose channel or stats row is missing (a deleted user) just has
/// no name or count; only a failed lookup marks the feed degraded.
pub fn merge(
    videos: Vec<Video>,
    names: Option<HashMap<String, String>>,
    views: Option<HashMap<String, u64>>,
) -> Feed {
    let degraded = names.is_none() || views.is_none();
    let videos = videos
        .into_iter()
        .map(|video| FeedVideo {
            channel_name: names
                .as_ref()
                .and_then(|n| n.get(&video.channel_id).cloned()),
            views: views.as_ref().and_then(|v| v.get(&video.video_id).copied()),
            video,
        })
        .collect();
    Feed { videos, degraded }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{VideoStatus, Visibility};

    fn video(id: &str, channel: &str) -> Video {
        Video {
            video_id: id.to_string(),
            channel_id: channel.to_string(),
            title: "t".to_string(),
            description: String::new(),
            genre: String::new(),
            tags: vec![],
            status: VideoStatus::Published,
            visibility: Visibility::Public,
            thumbnail_url: None,
            manifest_url: None,
            duration_seconds: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn merge_attaches_names_and_views() {
        let names = HashMap::from([("c1".to_string(), "Chan".to_string())]);
        let views = HashMap::from([("v1".to_string(), 7)]);
        let feed = merge(
            vec![video("v1", "c1"), video("v2", "gone")],
            Some(names),
            Some(views),
        );
        assert!(!feed.degraded);
        assert_eq!(feed.videos[0].channel_name.as_deref(), Some("Chan"));
        assert_eq!(feed.videos[0].views, Some(7));
        assert_eq!(feed.videos[1].channel_name, None);
    }

    #[test]
    fn a_failed_lookup_marks_the_feed_degraded() {
        let feed = merge(vec![video("v1", "c1")], Some(HashMap::new()), None);
        assert!(feed.degraded);
        let feed = merge(vec![video("v1", "c1")], None, Some(HashMap::new()));
        assert!(feed.degraded);
    }

    #[test]
    fn feed_json_keeps_the_video_fields_at_the_top_level() {
        let feed = merge(
            vec![video("v1", "c1")],
            Some(HashMap::from([("c1".to_string(), "Chan".to_string())])),
            Some(HashMap::from([("v1".to_string(), 3)])),
        );
        let json = serde_json::to_value(&feed).unwrap();
        assert_eq!(json["videos"][0]["video_id"], "v1");
        assert_eq!(json["videos"][0]["channel_name"], "Chan");
        assert_eq!(json["videos"][0]["views"], 3);
        assert_eq!(json["degraded"], false);
        let back: Feed = serde_json::from_value(json).unwrap();
        assert_eq!(back, feed);
    }

    #[test]
    fn unique_keeps_first_seen_order() {
        assert_eq!(unique(["b", "a", "b", ""].into_iter()), vec!["b", "a"]);
    }
}
