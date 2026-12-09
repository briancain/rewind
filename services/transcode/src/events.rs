//! The one event transcode publishes (docs/DESIGN.md §10.19).

use crate::state::AppState;

/// A video finished transcoding and is now published.
pub fn published(state: &AppState, video_id: &str) {
    state.events.emit(
        shared::events::VIDEO_PUBLISHED,
        format!(
            "video.published:{video_id}:{}",
            chrono::Utc::now().timestamp_millis()
        ),
        serde_json::json!({ "video_id": video_id }),
    );
}
