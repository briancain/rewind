use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use shared::error::AppError;

use crate::{
    models::{AddCommentRequest, CommentsResponse, ReactionResponse, StatsResponse},
    repo,
    state::AppState,
};

pub async fn like(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(video_id): Path<String>,
) -> Result<Json<ReactionResponse>, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let added = repo::toggle_reaction(&state.db, &video_id, &user_id, "like").await?;
    Ok(Json(ReactionResponse {
        action: if added { "added" } else { "removed" }.into(),
    }))
}

pub async fn dislike(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(video_id): Path<String>,
) -> Result<Json<ReactionResponse>, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let added = repo::toggle_reaction(&state.db, &video_id, &user_id, "dislike").await?;
    Ok(Json(ReactionResponse {
        action: if added { "added" } else { "removed" }.into(),
    }))
}

pub async fn add_comment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(video_id): Path<String>,
    Json(req): Json<AddCommentRequest>,
) -> Result<(StatusCode, Json<crate::models::Comment>), AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let comment = repo::add_comment(&state.db, &video_id, &user_id, &req.text).await?;
    // Ids only: never the author or the text.
    state.events.emit(
        shared::events::COMMENT_CREATED,
        format!("comment.created:{}", comment.comment_id),
        serde_json::json!({ "video_id": video_id, "comment_id": comment.comment_id }),
    );
    Ok((StatusCode::CREATED, Json(comment)))
}

pub async fn list_comments(
    State(state): State<AppState>,
    Path(video_id): Path<String>,
) -> Result<Json<CommentsResponse>, AppError> {
    let comments = repo::list_comments(&state.db, &video_id).await?;
    Ok(Json(CommentsResponse { comments }))
}

pub async fn record_view(
    State(state): State<AppState>,
    Path(video_id): Path<String>,
) -> StatusCode {
    if repo::increment_views(&state.db, &video_id).await.is_ok() {
        state.events.emit(
            shared::events::VIDEO_VIEWED,
            uuid::Uuid::new_v4().to_string(),
            serde_json::json!({ "video_id": video_id }),
        );
    }
    StatusCode::NO_CONTENT
}

pub async fn get_stats(
    State(state): State<AppState>,
    Path(video_id): Path<String>,
) -> Result<Json<StatsResponse>, AppError> {
    let stats = repo::get_stats(&state.db, &video_id).await?;
    Ok(Json(stats))
}

pub async fn like_comment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((video_id, comment_id)): Path<(String, String)>,
) -> Result<Json<ReactionResponse>, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let action =
        repo::toggle_comment_reaction(&state.db, &video_id, &comment_id, &user_id, "like").await?;
    Ok(Json(ReactionResponse { action }))
}

pub async fn dislike_comment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((video_id, comment_id)): Path<(String, String)>,
) -> Result<Json<ReactionResponse>, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let action =
        repo::toggle_comment_reaction(&state.db, &video_id, &comment_id, &user_id, "dislike")
            .await?;
    Ok(Json(ReactionResponse { action }))
}

pub async fn delete_comment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((video_id, comment_id)): Path<(String, String)>,
) -> Result<StatusCode, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    repo::delete_comment(&state.db, &video_id, &comment_id, &user_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn record_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(video_id): Path<String>,
) -> Result<StatusCode, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    repo::record_view_history(&state.db, &user_id, &video_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_history(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<crate::models::HistoryResponse>, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let entries = repo::get_view_history(&state.db, &user_id).await?;
    Ok(Json(crate::models::HistoryResponse { entries }))
}

pub async fn delete_history_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<StatusCode, AppError> {
    let user_id = state.auth.authenticate(&headers).await?;
    let watched_at = params
        .get("watched_at")
        .ok_or_else(|| AppError::BadRequest("missing watched_at".to_string()))?;
    // `watched_at` is the view_history range key — reject a blank value here rather than letting
    // DynamoDB refuse it as an unhandled error.
    shared::validate::key_field("watched_at", watched_at)?;
    repo::delete_view_history_entry(&state.db, &user_id, watched_at).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /stats?ids=a,b,c`: stats for up to 100 videos in one call, so a feed or search page doesn't
/// make one request per card. Unauthenticated, like `GET /videos/{id}/stats`. Every requested id
/// gets an entry; one with no activity yet reads as zeros.
pub async fn get_stats_many(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<crate::models::StatsList>, AppError> {
    let raw = params.get("ids").map(String::as_str).unwrap_or_default();
    let ids = shared::validate::id_list("ids", raw, shared::validate::MAX_BATCH_IDS)?;
    let stats = repo::get_stats_many(&state.db, &ids).await?;
    Ok(Json(crate::models::StatsList { stats }))
}
