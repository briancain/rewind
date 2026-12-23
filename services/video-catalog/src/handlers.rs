use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use shared::error::AppError;
use std::collections::HashMap;

use crate::models::*;
use crate::repo;
use crate::state::AppState;

pub async fn create_video(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateVideoRequest>,
) -> Result<(StatusCode, Json<Video>), AppError> {
    let user_id = state.auth.authenticate(&headers).await?;

    if req.title.trim().is_empty() {
        return Err(AppError::BadRequest("title is required".to_string()));
    }

    let video = repo::create_video(
        &state.db,
        &user_id,
        &req.title,
        &req.description,
        &req.genre,
        &req.tags,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(video)))
}

/// `GET /videos/{id}`: public and unlisted videos to anyone with the id; a private video only to its
/// owner, and the same 404 as a missing video to everyone else, so the record (title, description,
/// manifest) never reaches another caller. Identity is asked only for a private video. When identity
/// is down `caller` answers anonymous, so an owner briefly gets 404 on their own private video
/// rather than a 5xx.
pub async fn get_video(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(video_id): Path<String>,
) -> Result<Json<Video>, AppError> {
    let video = repo::get_video(&state.db, &video_id).await?;
    if video.visibility == Visibility::Private {
        let caller = state.auth.caller(&headers).await;
        if caller.as_deref() != Some(video.channel_id.as_str()) {
            return Err(AppError::NotFound("video not found".to_string()));
        }
    }
    Ok(Json(video))
}

/// `GET /videos`: a channel's videos (`?channel_id=`), the published, public videos among a list
/// of ids (`?ids=`), or the public catalog.
pub async fn list_videos(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, AppError> {
    if let Some(raw) = params.get("ids") {
        if params.contains_key("channel_id") {
            return Err(AppError::BadRequest(
                "ids and channel_id can't be combined".to_string(),
            ));
        }
        let ids = shared::validate::id_list("ids", raw, shared::validate::MAX_BATCH_IDS)?;
        let videos = repo::public_cards(&state.db, &ids).await?;
        return Ok(Json(CardList { videos }).into_response());
    }
    let mut videos = if let Some(channel_id) = params.get("channel_id") {
        // `channel_id` is the channel-index key condition — an empty value is a client error, not a
        // server fault (`?channel_id=` otherwise reached DynamoDB and became a 500).
        shared::validate::key_field("channel_id", channel_id)?;
        repo::list_by_channel(&state.db, channel_id).await?
    } else {
        repo::list_feed(&state.db).await?
    };

    // Hide owner-only videos (private AND unlisted) from everyone but the channel owner. Unlisted is
    // link-only, so listing it here would make it discoverable by anyone browsing the channel.
    let caller = state.auth.caller(&headers).await;
    videos.retain(|v| {
        v.visibility
            .is_listable_to(&v.channel_id, caller.as_deref())
    });

    Ok(Json(VideoList { videos }).into_response())
}

/// The `?ids=` answer. Never depends on the caller: owners get the same answer as anyone.
#[derive(serde::Serialize)]
struct CardList {
    videos: Vec<repo::Card>,
}

/// `GET /videos/feed`: public videos, newest first, each with its channel name and view count.
pub async fn feed(State(state): State<AppState>) -> Result<Json<crate::feed::Feed>, AppError> {
    Ok(Json(state.feed.feed(&state.db).await?))
}

pub async fn update_video(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(video_id): Path<String>,
    Json(req): Json<UpdateVideoRequest>,
) -> Result<StatusCode, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let video = repo::get_video(&state.db, &video_id).await?;

    if video.channel_id != user_id {
        return Err(AppError::Forbidden("not the video owner".to_string()));
    }

    repo::update_video(
        &state.db,
        &video_id,
        req.title.as_deref(),
        req.description.as_deref(),
        req.genre.as_deref(),
        req.tags.as_deref(),
        req.visibility.as_ref(),
    )
    .await?;

    // Search index stays in sync automatically: the videos DynamoDB stream feeds the search
    // service's consumer (EventBridge Pipe -> SQS FIFO), which re-indexes or removes the document
    // based on the new status/visibility.

    Ok(StatusCode::NO_CONTENT)
}

pub async fn update_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(video_id): Path<String>,
    Json(req): Json<UpdateStatusRequest>,
) -> Result<StatusCode, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let video = repo::get_video(&state.db, &video_id).await?;

    if video.channel_id != user_id {
        return Err(AppError::Forbidden("not the video owner".to_string()));
    }

    // Only the owner-settable statuses are allowed here; processing/failed/deleted are system-set.
    let status = match req.status.parse::<VideoStatus>() {
        Ok(s @ (VideoStatus::Draft | VideoStatus::Published)) => s,
        _ => return Err(AppError::BadRequest("invalid status".to_string())),
    };

    let previous = repo::update_status(&state.db, &video_id, status).await?;
    // Only a real change publishes, so a repeated call emits nothing.
    if status == VideoStatus::Published
        && previous.as_deref() != Some(VideoStatus::Published.as_str())
    {
        state.events.emit(
            shared::events::VIDEO_PUBLISHED,
            format!(
                "video.published:{video_id}:{}",
                chrono::Utc::now().timestamp_millis()
            ),
            serde_json::json!({ "video_id": video_id }),
        );
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn surf(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Video>, AppError> {
    let seed: u64 = params.get("seed").and_then(|s| s.parse().ok()).unwrap_or(0);
    let offset: usize = params
        .get("offset")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut ids = repo::get_published_video_ids(&state.db).await?;

    if ids.is_empty() {
        return Err(AppError::NotFound("no videos available".to_string()));
    }

    // Deterministic shuffle using seed
    use rand::seq::SliceRandom;
    use rand::SeedableRng;
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    ids.shuffle(&mut rng);

    let idx = offset % ids.len();
    let video = repo::get_video(&state.db, &ids[idx]).await?;
    Ok(Json(video))
}

pub async fn delete_video(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(video_id): Path<String>,
) -> Result<StatusCode, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let video = repo::get_video(&state.db, &video_id).await?;
    if video.channel_id != user_id {
        return Err(AppError::Forbidden("not your video".to_string()));
    }
    let previous = repo::delete_video(&state.db, &video_id).await?;
    if previous.as_deref() != Some(VideoStatus::Deleted.as_str()) {
        state.events.emit(
            shared::events::VIDEO_DELETED,
            format!("video.deleted:{video_id}"),
            serde_json::json!({ "video_id": video_id }),
        );
    }
    Ok(StatusCode::NO_CONTENT)
}
