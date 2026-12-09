//! Feed invalidation: drop the cached public feed when a video is published or deleted, so it shows
//! up (or disappears) before the 30-second cache expires. Consumes `video-catalog.feed-invalidation`
//! (docs/DESIGN.md §10.19).
//!
//! Deleting the key is idempotent, so a duplicate event costs nothing. The feed is rebuilt from an
//! eventually consistent index, so a rebuild right after the delete can still miss the change and
//! cache the old feed again: a second delete 2 seconds later catches that. An event older than the
//! cache's lifetime needs nothing, since the feed it would refresh has already expired.

use std::sync::Arc;
use std::time::Duration;

use shared::events::{Event, HandleError, VIDEO_DELETED, VIDEO_PUBLISHED};

use crate::feed::FeedService;

pub const QUEUE: &str = "video-catalog.feed-invalidation";
pub const PREFETCH: u16 = 20;
const FEED_TTL: Duration = Duration::from_secs(30);
const SECOND_DELETE_AFTER: Duration = Duration::from_secs(2);

pub async fn handle(feed: Arc<FeedService>, event: Event) -> Result<(), HandleError> {
    if event.event_type != VIDEO_PUBLISHED && event.event_type != VIDEO_DELETED {
        // Forward compatible: a type this consumer doesn't know is acknowledged, not dead-lettered.
        tracing::info!(event_type = event.event_type, "ignoring event type");
        return Ok(());
    }
    if event.video_id().is_none() {
        return Err(HandleError::Malformed("no video_id".to_string()));
    }
    if event.age() > FEED_TTL {
        return Ok(());
    }
    if !feed.invalidate().await {
        return Err(HandleError::Transient("cache delete failed".to_string()));
    }
    tokio::spawn(async move {
        tokio::time::sleep(SECOND_DELETE_AFTER).await;
        feed.invalidate().await;
    });
    Ok(())
}
