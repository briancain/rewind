//! `GET /recommendations?video_id=&limit=`: the "up next" rail for one video.
//!
//! On a cache miss, phase A asks catalog about the anchor (hard) and reads the feed (soft) at once;
//! phase B lists the anchor's channel (soft) if catalog confirmed the anchor; the three sources are
//! merged and the candidate ids cached. Every request, hit or miss, then runs phase C: catalog's
//! check of the anchor plus the candidates (hard) and social's view counts (soft) at once. Only
//! what that check returns as published and public is answered, so a cache can hold a video that
//! has since gone private without ever serving it.
//!
//! An anchor that isn't public (missing, private, unlisted, a draft) answers exactly like a
//! never-public one: from the one shared anchor-free list, with nothing from its channel.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use moka::future::Cache;
use serde::{Deserialize, Serialize};

use crate::merge::{self, Candidate, Checked, Reason};
use crate::trending::Trending;
use crate::upstream::{Card, Upstreams};

pub const DEFAULT_LIMIT: usize = 12;
pub const MAX_LIMIT: usize = 20;
/// Deadline for a whole answer when the candidates are cached (one catalog round trip).
pub const HIT_DEADLINE: Duration = Duration::from_millis(400);
/// Deadline when they are built (phase A, B and C: three round trips).
pub const MISS_DEADLINE: Duration = Duration::from_secs(1);
pub const CACHE_TTL: Duration = Duration::from_secs(300);
pub const DEGRADED_CACHE_TTL: Duration = Duration::from_secs(30);
pub const CACHE_ENTRIES: u64 = 1_000;

/// Fixed response bodies. Nothing from an upstream error ever reaches a body.
pub const CATALOG_UNAVAILABLE: &str = "catalog unavailable";
pub const INVALID_VIDEO_ID: &str = "invalid video_id";
pub const INVALID_LIMIT: &str = "invalid limit";
pub const OVERLOADED: &str = "overloaded";

const ANCHOR_FREE_KEY: &str = "-";

/// Which soft sources failed while building an entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Degraded {
    pub channel: bool,
    pub feed: bool,
    pub trending: bool,
}

impl Degraded {
    fn any(self) -> bool {
        self.channel || self.feed || self.trending
    }
}

/// Cached candidates for one anchor (or for none).
#[derive(Debug, Clone)]
pub struct Entry {
    pub anchor_channel: Option<String>,
    pub candidates: Vec<Candidate>,
    pub degraded: Degraded,
}

struct Expiry;

impl moka::Expiry<String, Arc<Entry>> for Expiry {
    fn expire_after_create(
        &self,
        _key: &String,
        value: &Arc<Entry>,
        _created_at: std::time::Instant,
    ) -> Option<Duration> {
        Some(if value.degraded.any() {
            DEGRADED_CACHE_TTL
        } else {
            CACHE_TTL
        })
    }
}

pub struct Recommender {
    pub upstreams: Upstreams,
    pub trending: Arc<Trending>,
    cache: Cache<String, Arc<Entry>>,
}

/// Why building an anchored entry stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildStop {
    CatalogDown,
    AnchorNotPublic,
}

#[derive(Debug, Deserialize)]
pub struct Params {
    pub video_id: Option<String>,
    pub limit: Option<String>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct RailVideo {
    pub video_id: String,
    pub channel_id: String,
    pub title: String,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<f64>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub views: Option<u64>,
    pub reason: Reason,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Rail {
    pub videos: Vec<RailVideo>,
    pub degraded: bool,
}

/// The answer, before it becomes an HTTP response.
#[derive(Debug, PartialEq)]
pub enum Answer {
    Rail(Rail),
    Unavailable,
}

impl Recommender {
    pub fn new(upstreams: Upstreams, trending: Arc<Trending>) -> Self {
        Self {
            upstreams,
            trending,
            cache: Cache::builder()
                .max_capacity(CACHE_ENTRIES)
                .expire_after(Expiry)
                .build(),
        }
    }

    /// The whole flow under the right deadline.
    pub async fn answer(&self, anchor: &str, limit: usize) -> Answer {
        let key = anchored_key(anchor);
        let deadline = if self.cache.contains_key(&key) {
            HIT_DEADLINE
        } else {
            MISS_DEADLINE
        };
        match tokio::time::timeout(deadline, self.answer_inner(anchor, limit)).await {
            Ok(answer) => answer,
            Err(_) => {
                tracing::warn!("recommendations missed its deadline");
                Answer::Unavailable
            }
        }
    }

    async fn answer_inner(&self, anchor: &str, limit: usize) -> Answer {
        let key = anchored_key(anchor);
        let built = self
            .cache
            .try_get_with(key.clone(), self.build_anchored(anchor))
            .await;
        let entry = match built {
            Ok(entry) => entry,
            Err(stop) if *stop == BuildStop::CatalogDown => return Answer::Unavailable,
            Err(_) => return self.answer_anchor_free(anchor, limit).await,
        };
        match self.check(Some(anchor), &entry, limit).await {
            Check::Answer(rail) => Answer::Rail(rail),
            Check::CatalogDown => Answer::Unavailable,
            Check::AnchorGone => {
                // Went private (or was deleted) since it was cached.
                self.cache.invalidate(&key).await;
                self.answer_anchor_free(anchor, limit).await
            }
        }
    }

    async fn answer_anchor_free(&self, anchor: &str, limit: usize) -> Answer {
        let entry = match self
            .cache
            .try_get_with(ANCHOR_FREE_KEY.to_string(), self.build_anchor_free())
            .await
        {
            Ok(entry) => entry,
            Err(_) => return Answer::Unavailable,
        };
        // The anchor is still sent to the check (and never answered), so the answer can't tell a
        // private anchor from a missing one.
        match self.check(Some(anchor), &entry, limit).await {
            Check::Answer(rail) => Answer::Rail(rail),
            // Only an anchored entry can lose its anchor.
            Check::CatalogDown | Check::AnchorGone => Answer::Unavailable,
        }
    }

    async fn build_anchored(&self, anchor: &str) -> Result<Arc<Entry>, BuildStop> {
        let anchor_ids = [anchor.to_string()];
        let (anchor_card, recent) =
            tokio::join!(self.upstreams.cards(&anchor_ids), self.upstreams.recent());
        let anchor_card = anchor_card.map_err(|_| BuildStop::CatalogDown)?;
        let Some(anchor_card) = public_card(anchor, &anchor_card) else {
            return Err(BuildStop::AnchorNotPublic);
        };
        let channel = self.upstreams.channel(&anchor_card.channel_id).await;
        let trending = self.trending.ids();
        let degraded = Degraded {
            channel: channel.is_err(),
            feed: recent.is_err(),
            trending: self.trending.degraded(Instant::now()),
        };
        let candidates = merge::merge(
            Some(anchor),
            channel.as_deref().unwrap_or_default(),
            &trending,
            recent.as_deref().unwrap_or_default(),
        );
        Ok(Arc::new(Entry {
            anchor_channel: Some(anchor_card.channel_id.clone()),
            candidates,
            degraded,
        }))
    }

    async fn build_anchor_free(&self) -> Result<Arc<Entry>, ()> {
        let recent = self.upstreams.recent().await;
        let trending = self.trending.ids();
        let degraded = Degraded {
            channel: false,
            feed: recent.is_err(),
            trending: self.trending.degraded(Instant::now()),
        };
        let candidates = merge::merge(None, &[], &trending, recent.as_deref().unwrap_or_default());
        Ok(Arc::new(Entry {
            anchor_channel: None,
            candidates,
            degraded,
        }))
    }

    /// Phase C.
    async fn check(&self, anchor: Option<&str>, entry: &Entry, limit: usize) -> Check {
        let mut ids: Vec<String> = anchor.map(str::to_string).into_iter().collect();
        ids.extend(entry.candidates.iter().map(|c| c.video_id.clone()));
        let candidate_ids: Vec<String> = entry
            .candidates
            .iter()
            .map(|c| c.video_id.clone())
            .collect();
        let (cards, views) = tokio::join!(
            self.upstreams.cards(&ids),
            self.upstreams.views(&candidate_ids)
        );
        let Ok(cards) = cards else {
            return Check::CatalogDown;
        };
        let anchor_public = anchor.is_some_and(|a| public_card(a, &cards).is_some());
        let anchored = entry.anchor_channel.is_some();
        if anchored && !anchor_public {
            return Check::AnchorGone;
        }
        let checked: Vec<Checked> = cards
            .iter()
            .map(|c| Checked {
                video_id: c.video_id.clone(),
                channel_id: c.channel_id.clone(),
                status: c.status.clone(),
                visibility: c.visibility.clone(),
            })
            .collect();
        let (kept, dropped) = merge::select(
            anchor,
            entry.anchor_channel.as_deref(),
            &entry.candidates,
            &checked,
            limit,
        );
        for d in dropped {
            shared::metrics::record_recommendations_dropped(d.label());
        }
        let social_failed = views.is_err();
        let views = views.unwrap_or_default();
        let videos: Vec<RailVideo> = kept
            .into_iter()
            .map(|(c, i)| {
                let card: &Card = &cards[i];
                RailVideo {
                    video_id: card.video_id.clone(),
                    channel_id: card.channel_id.clone(),
                    title: card.title.clone(),
                    thumbnail_url: card.thumbnail_url.clone(),
                    duration_seconds: card.duration_seconds,
                    created_at: card.created_at.clone(),
                    views: views.get(&card.video_id).copied(),
                    reason: c.reason,
                }
            })
            .collect();
        let d = entry.degraded;
        let trending_now = self.trending.degraded(Instant::now());
        for (dependency, failed) in [
            ("channel", d.channel),
            ("feed", d.feed),
            ("trending", d.trending || trending_now),
            ("social", social_failed),
        ] {
            if failed {
                shared::metrics::record_recommendations_degraded(dependency);
            }
        }
        Check::Answer(Rail {
            videos,
            degraded: d.any() || trending_now || social_failed,
        })
    }
}

enum Check {
    Answer(Rail),
    /// The anchored entry's anchor isn't public any more.
    AnchorGone,
    CatalogDown,
}

fn anchored_key(anchor: &str) -> String {
    format!("a:{anchor}")
}

/// The anchor's card, if catalog returned it as published and public.
fn public_card<'a>(anchor: &str, cards: &'a [Card]) -> Option<&'a Card> {
    cards
        .iter()
        .find(|c| c.video_id == anchor && c.status == "published" && c.visibility == "public")
}

/// Parse and check the query. Errors are fixed strings.
pub fn parse(params: &Params) -> Result<(String, usize), &'static str> {
    let anchor = params.video_id.as_deref().unwrap_or_default().trim();
    if anchor.is_empty()
        || anchor == ANCHOR_FREE_KEY
        || shared::validate::key_field("video_id", anchor).is_err()
        || anchor.contains(',')
    {
        return Err(INVALID_VIDEO_ID);
    }
    let limit = match params.limit.as_deref() {
        None => DEFAULT_LIMIT,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=MAX_LIMIT).contains(&n) => n,
            _ => return Err(INVALID_LIMIT),
        },
    };
    Ok((anchor.to_string(), limit))
}

/// The route handler. Takes no headers, so `Authorization` is never read or forwarded.
pub async fn recommendations(
    State(rec): State<Arc<Recommender>>,
    Query(params): Query<Params>,
) -> Response {
    let (anchor, limit) = match parse(&params) {
        Ok(p) => p,
        Err(body) => return (StatusCode::BAD_REQUEST, body).into_response(),
    };
    match rec.answer(&anchor, limit).await {
        Answer::Rail(rail) => {
            let outcome = if rail.degraded {
                "degraded"
            } else if rail.videos.is_empty() {
                "empty"
            } else {
                "full"
            };
            shared::metrics::record_recommendations_response(outcome);
            Json(rail).into_response()
        }
        Answer::Unavailable => {
            shared::metrics::record_recommendations_response("unavailable");
            (StatusCode::SERVICE_UNAVAILABLE, CATALOG_UNAVAILABLE).into_response()
        }
    }
}

/// The load-shed layer's answer when the route is full.
pub async fn overloaded(_: tower::BoxError) -> (StatusCode, &'static str) {
    shared::metrics::record_recommendations_response("shed");
    (StatusCode::SERVICE_UNAVAILABLE, OVERLOADED)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(video_id: Option<&str>, limit: Option<&str>) -> Params {
        Params {
            video_id: video_id.map(str::to_string),
            limit: limit.map(str::to_string),
        }
    }

    #[test]
    fn parse_checks_the_anchor_and_limit() {
        assert_eq!(
            parse(&params(Some("v1"), None)),
            Ok(("v1".into(), DEFAULT_LIMIT))
        );
        assert_eq!(
            parse(&params(Some("v1"), Some("20"))),
            Ok(("v1".into(), 20))
        );
        for bad in [
            None,
            Some(""),
            Some("  "),
            Some("a,b"),
            Some(ANCHOR_FREE_KEY),
        ] {
            assert_eq!(parse(&params(bad, None)), Err(INVALID_VIDEO_ID), "{bad:?}");
        }
        let long = "x".repeat(2048);
        assert_eq!(parse(&params(Some(&long), None)), Err(INVALID_VIDEO_ID));
        for bad in ["0", "21", "-1", "x", ""] {
            assert_eq!(
                parse(&params(Some("v1"), Some(bad))),
                Err(INVALID_LIMIT),
                "{bad}"
            );
        }
    }
}
