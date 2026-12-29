use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use shared::error::AppError;
use std::collections::HashMap;

use crate::models::*;
use crate::password;
use crate::repo;
use crate::sessions;
use crate::state::AppState;
use crate::validate;

pub async fn register(
    State(state): State<AppState>,
    Json(req): Json<RegisterRequest>,
) -> Result<(StatusCode, Json<AuthResponse>), AppError> {
    validate::register(&req)?;

    // An early, friendly check; create_user_with_invite is what makes the code single-use.
    repo::validate_invite_code(&state.db, &req.invite_code).await?;

    if repo::find_user_by_email(&state.db, &req.email)
        .await?
        .is_some()
    {
        return Err(AppError::Conflict("email already registered".to_string()));
    }

    let password_hash = password::hash_password(&req.password).map_err(AppError::internal)?;

    let user_id = repo::create_user_with_invite(
        &state.db,
        &req.email,
        &req.display_name,
        &password_hash,
        &req.invite_code,
    )
    .await?;

    let verify_token = repo::create_verification_token(&state.db, &user_id).await?;

    if let Some(ses) = &state.ses {
        let link = format!("{}/verify?token={}", state.base_url, verify_token);
        let _ = send_verification_email(ses, &state.from_email, &req.email, &link).await;
    }

    let token = repo::create_session(&state.db, &user_id).await?;
    Ok((StatusCode::CREATED, Json(AuthResponse { token, user_id })))
}

pub async fn verify_email(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let token = params
        .get("token")
        .ok_or_else(|| AppError::BadRequest("missing token".to_string()))?;

    let user_id = repo::consume_verification_token(&state.db, token).await?;
    repo::mark_email_verified(&state.db, &user_id).await?;

    Ok((StatusCode::OK, Json(serde_json::json!({"verified": true}))))
}

pub async fn login(
    State(state): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> Result<Json<AuthResponse>, AppError> {
    validate::login(&req)?;

    let user = repo::find_user_by_email(&state.db, &req.email)
        .await?
        .ok_or_else(|| AppError::Unauthorized("invalid credentials".to_string()))?;

    let hash = user
        .get("password_hash")
        .and_then(|v| v.as_s().ok())
        .ok_or_else(|| AppError::Internal("bad user data".to_string()))?;

    if !password::verify_password(&req.password, hash) {
        return Err(AppError::Unauthorized("invalid credentials".to_string()));
    }

    let user_id = user
        .get("user_id")
        .and_then(|v| v.as_s().ok())
        .cloned()
        .ok_or_else(|| AppError::Internal("bad user data".to_string()))?;

    let token = repo::create_session(&state.db, &user_id).await?;
    Ok(Json(AuthResponse { token, user_id }))
}

pub async fn logout(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Result<StatusCode, AppError> {
    let token = shared::auth::extract_token(&headers)?;
    repo::delete_session(&state.db, &token).await?;
    // In the same request, so other services stop accepting the token now rather than when the
    // cached answer expires (RFC 7009 §2.1).
    sessions::forget(&state.cache, &[token]).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Change the authenticated user's password. Verifies the current password, sets a new argon2 hash,
/// and invalidates all of the user's OTHER sessions (the current session stays valid).
pub async fn change_password(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ChangePasswordRequest>,
) -> Result<StatusCode, AppError> {
    // Authenticate, capturing the current session token so we can keep it alive.
    let token = shared::auth::extract_token(&headers)?;
    let user_id = repo::get_session_user_id(&state.db, &token).await?;

    validate::password(&req.new_password)?;

    let current_hash = repo::get_password_hash(&state.db, &user_id).await?;
    if !password::verify_password(&req.current_password, &current_hash) {
        return Err(AppError::Unauthorized(
            "current password is incorrect".to_string(),
        ));
    }

    let new_hash = password::hash_password(&req.new_password).map_err(AppError::internal)?;
    repo::update_password(&state.db, &user_id, &new_hash).await?;

    // Log out other devices; keep the caller's current session.
    let invalidated = repo::delete_other_sessions(&state.db, &user_id, &token).await?;
    sessions::forget(&state.cache, &invalidated).await;
    tracing::info!(user_id = %user_id, invalidated_sessions = invalidated.len(), "password changed");

    Ok(StatusCode::NO_CONTENT)
}

pub async fn me(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<UserProfile>, AppError> {
    let token = shared::auth::extract_token(&headers)?;
    let user_id = repo::get_session_user_id(&state.db, &token).await?;
    let profile = repo::get_user_by_id(&state.db, &user_id).await?;
    Ok(Json(profile))
}

// --- Introspection (for the other services) ---

/// `POST /internal/introspect`, after RFC 7662: is this session token valid, and whose is it?
/// The caller must present its own credential (see `callers`); a bad caller gets 401, while a bad
/// *token* gets `200 {"active": false}` with no reason, so the endpoint can't be used to learn why
/// a stolen token stopped working.
pub async fn introspect(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<sessions::Introspection>, AppError> {
    // The caller is checked before the body is parsed, so an unknown caller always gets 401.
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    state.callers.verify(bearer).await?;
    let token = url::form_urlencoded::parse(&body)
        .find(|(k, _)| k == "token")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    Ok(Json(
        sessions::introspect(&state.db, &state.cache, &token).await?,
    ))
}

// --- Email ---

// Returns `AppError` rather than `aws_sdk_ses::Error` for the same reason as the dynamo helpers: the
// SDK error is ~176 bytes and trips `clippy::result_large_err`.
async fn send_verification_email(
    ses: &aws_sdk_ses::Client,
    from: &str,
    to: &str,
    link: &str,
) -> Result<(), AppError> {
    ses.send_email()
        .source(from)
        .destination(
            aws_sdk_ses::types::Destination::builder()
                .to_addresses(to)
                .build(),
        )
        .message(
            aws_sdk_ses::types::Message::builder()
                .subject(
                    aws_sdk_ses::types::Content::builder()
                        .data("Verify your Rewind account")
                        .build()
                        .unwrap(),
                )
                .body(
                    aws_sdk_ses::types::Body::builder()
                        .html(
                            aws_sdk_ses::types::Content::builder()
                                .data(format!(
                                    "<h1>Welcome to Rewind!</h1><p>Click <a href=\"{}\">here</a> to verify your email.</p>",
                                    link
                                ))
                                .build()
                                .unwrap(),
                        )
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .map_err(AppError::internal)?;
    Ok(())
}

pub async fn get_user(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let profile = repo::get_user_by_id(&state.db, &user_id).await?;
    Ok(Json(serde_json::json!({
        "user_id": profile.user_id,
        "display_name": profile.display_name,
    })))
}

/// `GET /users?ids=a,b,c`: public profiles for up to 100 users in one call, so a page listing many
/// videos or comments resolves every name at once instead of one request per user. Unauthenticated,
/// like `GET /users/{id}`, and returns the same public fields. Unknown ids are left out.
pub async fn list_users(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<PublicUserList>, AppError> {
    let raw = params.get("ids").map(String::as_str).unwrap_or_default();
    let ids = shared::validate::id_list("ids", raw, shared::validate::MAX_BATCH_IDS)?;
    let users = repo::get_public_users(&state.db, &ids).await?;
    Ok(Json(PublicUserList { users }))
}
