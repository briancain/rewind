use axum::{extract::State, http::HeaderMap, http::StatusCode, Json};
use shared::error::AppError;

use crate::authz;
use crate::models::*;
use crate::repo;
use crate::state::AppState;

/// Confirm the authenticated caller owns `video_id`. Runs before any S3 or SQS call, so a non-owner
/// never gets a presigned URL or a transcode job.
async fn authorize_owner(state: &AppState, user_id: &str, video_id: &str) -> Result<(), AppError> {
    shared::validate::key_field("video_id", video_id)?;
    let target = repo::get_upload_target(&state.db, video_id).await?;
    authz::authorize_upload(user_id, target.as_ref())
}

pub async fn initiate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<InitiateRequest>,
) -> Result<(StatusCode, Json<InitiateResponse>), AppError> {
    let user_id = shared::auth::authenticate(&state.db, &headers).await?;

    if req.filename.trim().is_empty() {
        return Err(AppError::BadRequest("filename is required".to_string()));
    }
    if req.part_count == 0 {
        return Err(AppError::BadRequest(
            "part_count must be at least 1".to_string(),
        ));
    }
    if !req.content_type.starts_with("video/") {
        return Err(AppError::BadRequest(
            "content_type must be a video MIME type".to_string(),
        ));
    }

    authorize_owner(&state, &user_id, &req.video_id).await?;

    let key = format!("{}{}", authz::raw_key_prefix(&req.video_id), req.filename);

    let upload_id =
        repo::initiate_multipart(&state.s3, &state.bucket, &key, &req.content_type).await?;

    let presigned_urls =
        repo::generate_presigned_urls(&state.s3, &state.bucket, &key, &upload_id, req.part_count)
            .await?;

    Ok((
        StatusCode::OK,
        Json(InitiateResponse {
            upload_id,
            s3_key: key,
            presigned_urls,
        }),
    ))
}

pub async fn complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CompleteRequest>,
) -> Result<Json<CompleteResponse>, AppError> {
    let user_id = shared::auth::authenticate(&state.db, &headers).await?;

    if req.upload_id.trim().is_empty() {
        return Err(AppError::BadRequest("upload_id is required".to_string()));
    }
    if req.s3_key.trim().is_empty() {
        return Err(AppError::BadRequest("s3_key is required".to_string()));
    }

    authorize_owner(&state, &user_id, &req.video_id).await?;
    authz::check_key_belongs_to_video(&req.video_id, &req.s3_key)?;

    let parts = repo::list_parts(&state.s3, &state.bucket, &req.s3_key, &req.upload_id).await?;
    if parts.is_empty() {
        return Err(AppError::BadRequest(
            "no uploaded parts found for upload_id".to_string(),
        ));
    }

    repo::complete_multipart(
        &state.s3,
        &state.bucket,
        &req.s3_key,
        &req.upload_id,
        &parts,
    )
    .await?;

    repo::enqueue_transcode_job(
        &state.sqs,
        &state.queue_url,
        &req.video_id,
        &req.s3_key,
        &state.bucket,
    )
    .await?;

    Ok(Json(CompleteResponse {
        message: "upload complete, transcode job enqueued".to_string(),
        s3_key: req.s3_key,
    }))
}
