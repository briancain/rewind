//! Calls to catalog and social. Every call is anonymous: no `Authorization` header is ever sent,
//! so what comes back is what any visitor could see.
//!
//! Errors carry a fixed kind only. reqwest's error text includes the URL, and these URLs hold
//! candidate ids (private ones too, since trending holds them), so the text never reaches a
//! response body; it is logged with the URL stripped.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::http::Method;
use serde::{de::DeserializeOwned, Deserialize};
use shared::metrics::record_client;

/// Per-call timeout when `UPSTREAM_TIMEOUT_MS` is unset.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(300);

/// Why an upstream call failed. Fixed strings only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamError {
    Timeout,
    Connect,
    Status,
    Body,
    Other,
}

impl UpstreamError {
    pub fn kind(self) -> &'static str {
        match self {
            UpstreamError::Timeout => "timeout",
            UpstreamError::Connect => "connect",
            UpstreamError::Status => "status",
            UpstreamError::Body => "body",
            UpstreamError::Other => "other",
        }
    }
}

/// A video as catalog's `GET /videos?ids=` returns it.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Card {
    pub video_id: String,
    #[serde(default)]
    pub channel_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub visibility: String,
}

#[derive(Deserialize)]
struct Cards {
    videos: Vec<Card>,
}

/// The fields of a listing or feed entry this service reads.
#[derive(Deserialize)]
struct Listed {
    video_id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    visibility: String,
}

#[derive(Deserialize)]
struct Listing {
    videos: Vec<Listed>,
}

#[derive(Deserialize)]
struct StatsList {
    stats: Vec<Stat>,
}

#[derive(Deserialize)]
struct Stat {
    video_id: String,
    views: u64,
}

pub struct Upstreams {
    http: reqwest::Client,
    catalog: String,
    social: String,
}

impl Upstreams {
    pub fn new(catalog: &str, social: &str, timeout: Duration) -> Self {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .build()
            .expect("http client");
        Self {
            http,
            catalog: catalog.trim_end_matches('/').to_string(),
            social: social.trim_end_matches('/').to_string(),
        }
    }

    /// Reads `CATALOG_URL`, `SOCIAL_URL` (both required) and `UPSTREAM_TIMEOUT_MS`.
    pub fn from_env() -> Self {
        let catalog = std::env::var("CATALOG_URL").expect("CATALOG_URL must be set");
        let social = std::env::var("SOCIAL_URL").expect("SOCIAL_URL must be set");
        let timeout = std::env::var("UPSTREAM_TIMEOUT_MS")
            .map(|v| {
                Duration::from_millis(v.parse().expect("UPSTREAM_TIMEOUT_MS must be a number"))
            })
            .unwrap_or(DEFAULT_TIMEOUT);
        Self::new(&catalog, &social, timeout)
    }

    /// Catalog's check: the published, public videos among `ids`.
    pub async fn cards(&self, ids: &[String]) -> Result<Vec<Card>, UpstreamError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/videos", self.catalog);
        let cards: Cards = self
            .get("video-catalog", &url, &[("ids", ids.join(","))])
            .await?;
        Ok(cards.videos)
    }

    /// The published, public videos of one channel, as an anonymous visitor sees the listing.
    pub async fn channel(&self, channel_id: &str) -> Result<Vec<String>, UpstreamError> {
        let url = format!("{}/videos", self.catalog);
        let listing: Listing = self
            .get(
                "video-catalog",
                &url,
                &[("channel_id", channel_id.to_string())],
            )
            .await?;
        Ok(public_ids(listing))
    }

    /// The public feed, newest first.
    pub async fn recent(&self) -> Result<Vec<String>, UpstreamError> {
        let url = format!("{}/videos/feed", self.catalog);
        let listing: Listing = self.get("video-catalog", &url, &[]).await?;
        Ok(public_ids(listing))
    }

    /// View counts by video id.
    pub async fn views(&self, ids: &[String]) -> Result<HashMap<String, u64>, UpstreamError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let url = format!("{}/stats", self.social);
        let stats: StatsList = self.get("social", &url, &[("ids", ids.join(","))]).await?;
        Ok(stats
            .stats
            .into_iter()
            .map(|s| (s.video_id, s.views))
            .collect())
    }

    async fn get<T: DeserializeOwned>(
        &self,
        server: &'static str,
        url: &str,
        query: &[(&str, String)],
    ) -> Result<T, UpstreamError> {
        let started = Instant::now();
        let response = match self.http.get(url).query(query).send().await {
            Ok(r) => r,
            Err(e) => {
                let kind = if e.is_timeout() {
                    UpstreamError::Timeout
                } else if e.is_connect() {
                    UpstreamError::Connect
                } else {
                    UpstreamError::Other
                };
                record_client(
                    server,
                    &Method::GET,
                    None,
                    Some(kind.kind()),
                    started.elapsed(),
                );
                tracing::warn!(server, error = %e.without_url(), "upstream call failed");
                return Err(kind);
            }
        };
        let status = response.status();
        if !status.is_success() {
            record_client(
                server,
                &Method::GET,
                Some(status),
                Some("status"),
                started.elapsed(),
            );
            tracing::warn!(server, %status, "upstream call failed");
            return Err(UpstreamError::Status);
        }
        match response.json::<T>().await {
            Ok(body) => {
                record_client(server, &Method::GET, Some(status), None, started.elapsed());
                Ok(body)
            }
            Err(e) => {
                record_client(
                    server,
                    &Method::GET,
                    Some(status),
                    Some("body"),
                    started.elapsed(),
                );
                tracing::warn!(server, error = %e.without_url(), "upstream answer unreadable");
                Err(UpstreamError::Body)
            }
        }
    }
}

/// Listings already hide what an anonymous caller can't see; keep only published and public anyway
/// (a listing includes drafts and processing videos of the channel).
fn public_ids(listing: Listing) -> Vec<String> {
    listing
        .videos
        .into_iter()
        .filter(|v| v.status == "published" && v.visibility == "public")
        .map(|v| v.video_id)
        .collect()
}
