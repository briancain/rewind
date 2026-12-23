//! Minimal response DTOs the canary deserializes from the services. These intentionally mirror only
//! the fields the canary asserts on (the services own the authoritative shapes), so the canary is
//! resilient to additive response changes.

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct AuthResponse {
    pub token: String,
    pub user_id: String,
}

#[derive(Debug, Deserialize)]
pub struct Profile {
    pub user_id: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub display_name: String,
}

#[derive(Debug, Deserialize)]
pub struct VideoView {
    pub video_id: String,
    #[serde(default)]
    pub channel_id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub visibility: String,
    #[serde(default)]
    pub genre: String,
    /// Added by the catalog's feed; absent on other endpoints and when its lookup failed.
    #[serde(default)]
    pub channel_name: Option<String>,
    #[serde(default)]
    pub views: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct Feed {
    pub videos: Vec<VideoView>,
    /// True when the catalog served the feed without names or view counts.
    #[serde(default)]
    pub degraded: bool,
}

/// catalog's `GET /videos?ids=`.
#[derive(Debug, Deserialize)]
pub struct VideoBatch {
    pub videos: Vec<VideoView>,
}

#[derive(Debug, Deserialize)]
pub struct RailVideo {
    pub video_id: String,
    #[serde(default)]
    pub reason: String,
}

/// recommendations' `GET /recommendations`.
#[derive(Debug, Deserialize)]
pub struct Rail {
    pub videos: Vec<RailVideo>,
    pub degraded: bool,
}

#[derive(Debug, Deserialize)]
pub struct StreamUrl {
    #[serde(default)]
    pub video_id: String,
    pub url: String,
}

#[derive(Debug, Deserialize)]
pub struct CommentResponse {
    pub comment_id: String,
}

#[derive(Debug, Deserialize)]
pub struct ReactionResponse {
    pub action: String,
}

#[derive(Debug, Deserialize)]
pub struct Stats {
    #[serde(default)]
    pub likes: i64,
    #[serde(default)]
    pub dislikes: i64,
    #[serde(default)]
    pub views: i64,
    #[serde(default)]
    pub comment_count: i64,
}

/// `GET /users?ids=`. Kept as raw JSON so the canary can see any field beyond the public two.
#[derive(Debug, Deserialize)]
pub struct BatchUsers {
    pub users: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct BatchStatsEntry {
    pub video_id: String,
}

/// `GET /stats?ids=`.
#[derive(Debug, Deserialize)]
pub struct BatchStats {
    pub stats: Vec<BatchStatsEntry>,
}

#[derive(Debug, Deserialize)]
pub struct SearchHit {
    pub video_id: String,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Deserialize)]
pub struct SearchResponse {
    pub results: Vec<SearchHit>,
    #[serde(default)]
    pub total: u64,
}
