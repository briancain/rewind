use aws_sdk_dynamodb::{
    error::SdkError,
    operation::transact_write_items::TransactWriteItemsError,
    types::{AttributeValue, Put, TransactWriteItem, Update},
    Client,
};
use shared::error::AppError;
use std::collections::HashMap;
use uuid::Uuid;

use crate::models::{PublicUser, UserProfile};

// --- Invite Codes ---

pub async fn validate_invite_code(db: &Client, code: &str) -> Result<(), AppError> {
    let mut key = HashMap::new();
    key.insert("code".to_string(), AttributeValue::S(code.to_string()));

    let item = shared::dynamo::get_item(db, &shared::tables::table("invite_codes"), key)
        .await?
        .ok_or_else(|| AppError::BadRequest(INVITE_REJECTED.to_string()))?;

    let used = item
        .get("used")
        .and_then(|v| v.as_bool().ok())
        .copied()
        .unwrap_or(true);

    if used {
        return Err(AppError::BadRequest(INVITE_REJECTED.to_string()));
    }
    Ok(())
}

// --- Users ---

pub async fn find_user_by_email(
    db: &Client,
    email: &str,
) -> Result<Option<HashMap<String, AttributeValue>>, AppError> {
    let results = shared::dynamo::query_by_index(
        db,
        &shared::tables::table("users"),
        "email-index",
        "email",
        AttributeValue::S(email.to_string()),
    )
    .await?;

    Ok(results.into_iter().next())
}

const INVITE_REJECTED: &str = "invalid or already used invite code";

/// Create the user and use up the invite code in one transaction, so two registrations racing for a
/// code can't both get an account: the invite update is conditional on the code being unused, and
/// if it fails the user row isn't written either. A conflict with a transaction still in flight is
/// retried, since it doesn't say whether the other one committed.
pub async fn create_user_with_invite(
    db: &Client,
    email: &str,
    display_name: &str,
    password_hash: &str,
    invite_code: &str,
) -> Result<String, AppError> {
    const ATTEMPTS: u32 = 3;
    let user_id = Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let items = registration_items(
        &user_id,
        email,
        display_name,
        password_hash,
        invite_code,
        &now,
    )?;

    for attempt in 1..=ATTEMPTS {
        let result = db
            .transact_write_items()
            .set_transact_items(Some(items.clone()))
            .send()
            .await;
        let err = match result {
            Ok(_) => return Ok(user_id),
            Err(e) => e,
        };
        let codes = cancellation_codes(&err);
        match registration_outcome(codes.as_deref()) {
            Outcome::InviteRejected => {
                return Err(AppError::BadRequest(INVITE_REJECTED.to_string()))
            }
            Outcome::Conflict if attempt < ATTEMPTS => {
                tokio::time::sleep(std::time::Duration::from_millis(50 * u64::from(attempt))).await;
            }
            Outcome::Conflict => {
                return Err(AppError::Conflict(
                    "invite code is being used by another registration; try again".to_string(),
                ))
            }
            Outcome::Other => return Err(AppError::internal(err)),
        }
    }
    unreachable!("the loop returns on its last attempt")
}

fn registration_items(
    user_id: &str,
    email: &str,
    display_name: &str,
    password_hash: &str,
    invite_code: &str,
    now: &str,
) -> Result<Vec<TransactWriteItem>, AppError> {
    let s = |v: &str| AttributeValue::S(v.to_string());
    let user = HashMap::from([
        ("user_id".to_string(), s(user_id)),
        ("email".to_string(), s(email)),
        ("display_name".to_string(), s(display_name)),
        ("password_hash".to_string(), s(password_hash)),
        ("email_verified".to_string(), AttributeValue::Bool(false)),
        ("created_at".to_string(), s(now)),
    ]);
    let put_user = Put::builder()
        .table_name(shared::tables::table("users"))
        .set_item(Some(user))
        .build()
        .map_err(AppError::internal)?;
    let use_invite = Update::builder()
        .table_name(shared::tables::table("invite_codes"))
        .key("code", s(invite_code))
        .update_expression("SET used = :t, used_at = :now, used_by = :user")
        .condition_expression("attribute_exists(code) AND used = :f")
        .expression_attribute_values(":t", AttributeValue::Bool(true))
        .expression_attribute_values(":f", AttributeValue::Bool(false))
        .expression_attribute_values(":now", s(now))
        .expression_attribute_values(":user", s(user_id))
        .build()
        .map_err(AppError::internal)?;
    // Order matters: registration_outcome reads the invite's reason at index 1.
    Ok(vec![
        TransactWriteItem::builder().put(put_user).build(),
        TransactWriteItem::builder().update(use_invite).build(),
    ])
}

/// The per-item cancellation codes of a cancelled transaction, or None for any other error.
fn cancellation_codes(err: &SdkError<TransactWriteItemsError>) -> Option<Vec<String>> {
    match err.as_service_error()? {
        TransactWriteItemsError::TransactionCanceledException(e) => Some(
            e.cancellation_reasons()
                .iter()
                .map(|r| r.code().unwrap_or("None").to_string())
                .collect(),
        ),
        _ => None,
    }
}

#[derive(Debug, PartialEq)]
enum Outcome {
    InviteRejected,
    Conflict,
    Other,
}

fn registration_outcome(codes: Option<&[String]>) -> Outcome {
    let Some(codes) = codes else {
        return Outcome::Other;
    };
    match codes.get(1).map(String::as_str) {
        Some("ConditionalCheckFailed") => Outcome::InviteRejected,
        _ if codes.iter().any(|c| c == "TransactionConflict") => Outcome::Conflict,
        _ => Outcome::Other,
    }
}

pub async fn get_user_by_id(db: &Client, user_id: &str) -> Result<UserProfile, AppError> {
    let mut key = HashMap::new();
    key.insert(
        "user_id".to_string(),
        AttributeValue::S(user_id.to_string()),
    );

    let item = shared::dynamo::get_item(db, &shared::tables::table("users"), key)
        .await?
        .ok_or_else(|| AppError::NotFound("user not found".to_string()))?;

    Ok(parse_user_profile(&item))
}

pub async fn mark_email_verified(db: &Client, user_id: &str) -> Result<(), AppError> {
    db.update_item()
        .table_name(shared::tables::table("users"))
        .key("user_id", AttributeValue::S(user_id.to_string()))
        .update_expression("SET email_verified = :v")
        .expression_attribute_values(":v", AttributeValue::Bool(true))
        .send()
        .await
        .map_err(AppError::internal)?;
    Ok(())
}

fn parse_user_profile(item: &HashMap<String, AttributeValue>) -> UserProfile {
    UserProfile {
        user_id: item
            .get("user_id")
            .and_then(|v| v.as_s().ok())
            .cloned()
            .unwrap_or_default(),
        email: item
            .get("email")
            .and_then(|v| v.as_s().ok())
            .cloned()
            .unwrap_or_default(),
        display_name: item
            .get("display_name")
            .and_then(|v| v.as_s().ok())
            .cloned()
            .unwrap_or_default(),
        email_verified: item
            .get("email_verified")
            .and_then(|v| v.as_bool().ok())
            .copied()
            .unwrap_or(false),
        created_at: item
            .get("created_at")
            .and_then(|v| v.as_s().ok())
            .cloned()
            .unwrap_or_default(),
    }
}

// --- Verification Tokens ---

pub async fn create_verification_token(db: &Client, user_id: &str) -> Result<String, AppError> {
    let token = Uuid::new_v4().to_string();
    let ttl = (chrono::Utc::now().timestamp() + 86400).to_string();

    let mut item = HashMap::new();
    item.insert("token".to_string(), AttributeValue::S(token.clone()));
    item.insert(
        "user_id".to_string(),
        AttributeValue::S(user_id.to_string()),
    );
    item.insert("ttl".to_string(), AttributeValue::N(ttl));

    shared::dynamo::put_item(db, &shared::tables::table("verification_tokens"), item).await?;
    Ok(token)
}

pub async fn consume_verification_token(db: &Client, token: &str) -> Result<String, AppError> {
    let mut key = HashMap::new();
    key.insert("token".to_string(), AttributeValue::S(token.to_string()));

    let item = shared::dynamo::get_item(
        db,
        &shared::tables::table("verification_tokens"),
        key.clone(),
    )
    .await?
    .ok_or_else(|| AppError::NotFound("invalid token".to_string()))?;

    let user_id = item
        .get("user_id")
        .and_then(|v| v.as_s().ok())
        .cloned()
        .ok_or_else(|| AppError::Internal("bad token data".to_string()))?;

    let _ =
        shared::dynamo::delete_item(db, &shared::tables::table("verification_tokens"), key).await;
    Ok(user_id)
}

// --- Sessions ---

pub async fn create_session(db: &Client, user_id: &str) -> Result<String, AppError> {
    let token = Uuid::new_v4().to_string();
    let ttl = (chrono::Utc::now().timestamp() + 7 * 86400).to_string();

    let mut item = HashMap::new();
    item.insert(
        "session_token".to_string(),
        AttributeValue::S(token.clone()),
    );
    item.insert(
        "user_id".to_string(),
        AttributeValue::S(user_id.to_string()),
    );
    item.insert("ttl".to_string(), AttributeValue::N(ttl));

    shared::dynamo::put_item(db, &shared::tables::table("sessions"), item).await?;
    Ok(token)
}

pub async fn delete_session(db: &Client, session_token: &str) -> Result<(), AppError> {
    let mut key = HashMap::new();
    key.insert(
        "session_token".to_string(),
        AttributeValue::S(session_token.to_string()),
    );
    shared::dynamo::delete_item(db, &shared::tables::table("sessions"), key).await?;
    Ok(())
}

/// A stored session. `expires_at` is the table's TTL attribute (unix seconds). DynamoDB deletes
/// expired items lazily, so an item may still exist after it expires: callers must check.
pub struct Session {
    pub user_id: String,
    pub expires_at: i64,
}

pub async fn get_session(db: &Client, session_token: &str) -> Result<Option<Session>, AppError> {
    let mut key = HashMap::new();
    key.insert(
        "session_token".to_string(),
        AttributeValue::S(session_token.to_string()),
    );

    let Some(item) = shared::dynamo::get_item(db, &shared::tables::table("sessions"), key).await?
    else {
        return Ok(None);
    };

    let user_id = item
        .get("user_id")
        .and_then(|v| v.as_s().ok())
        .cloned()
        .ok_or_else(|| AppError::Internal("bad session data".to_string()))?;
    let expires_at = item
        .get("ttl")
        .and_then(|v| v.as_n().ok())
        .and_then(|n| n.parse::<i64>().ok())
        .ok_or_else(|| AppError::Internal("bad session data".to_string()))?;
    Ok(Some(Session {
        user_id,
        expires_at,
    }))
}

/// The user a live session belongs to; 401 if the session is missing or expired.
pub async fn get_session_user_id(db: &Client, session_token: &str) -> Result<String, AppError> {
    match get_session(db, session_token).await? {
        Some(s) if s.expires_at > chrono::Utc::now().timestamp() => Ok(s.user_id),
        Some(_) => Err(AppError::Unauthorized("session expired".to_string())),
        None => Err(AppError::Unauthorized("invalid session".to_string())),
    }
}

// --- Password management ---

/// Fetch a user's stored argon2 password hash by user_id (for verifying the current password).
pub async fn get_password_hash(db: &Client, user_id: &str) -> Result<String, AppError> {
    let mut key = HashMap::new();
    key.insert(
        "user_id".to_string(),
        AttributeValue::S(user_id.to_string()),
    );

    let item = shared::dynamo::get_item(db, &shared::tables::table("users"), key)
        .await?
        .ok_or_else(|| AppError::NotFound("user not found".to_string()))?;

    item.get("password_hash")
        .and_then(|v| v.as_s().ok())
        .cloned()
        .ok_or_else(|| AppError::Internal("bad user data".to_string()))
}

pub async fn update_password(db: &Client, user_id: &str, new_hash: &str) -> Result<(), AppError> {
    db.update_item()
        .table_name(shared::tables::table("users"))
        .key("user_id", AttributeValue::S(user_id.to_string()))
        .update_expression("SET password_hash = :h")
        .expression_attribute_values(":h", AttributeValue::S(new_hash.to_string()))
        .send()
        .await
        .map_err(AppError::internal)?;
    Ok(())
}

/// Delete all of a user's sessions except `keep_token` (used to log out other devices on password
/// change). Uses the sessions `user-id-index` GSI. Returns the deleted tokens.
pub async fn delete_other_sessions(
    db: &Client,
    user_id: &str,
    keep_token: &str,
) -> Result<Vec<String>, AppError> {
    let items = shared::dynamo::query_by_index(
        db,
        &shared::tables::table("sessions"),
        "user-id-index",
        "user_id",
        AttributeValue::S(user_id.to_string()),
    )
    .await?;

    let mut deleted = Vec::new();
    for item in items {
        let Some(token) = item.get("session_token").and_then(|v| v.as_s().ok()) else {
            continue;
        };
        if token == keep_token {
            continue;
        }
        let mut key = HashMap::new();
        key.insert(
            "session_token".to_string(),
            AttributeValue::S(token.clone()),
        );
        shared::dynamo::delete_item(db, &shared::tables::table("sessions"), key).await?;
        deleted.push(token.clone());
    }
    Ok(deleted)
}

// --- Batch reads ---

/// Public profiles for many users in one round trip. Ids with no user are left out; results follow
/// the order of `ids`. Reads only the two public attributes, so no email or hash leaves the table.
pub async fn get_public_users(db: &Client, ids: &[String]) -> Result<Vec<PublicUser>, AppError> {
    let keys = ids
        .iter()
        .map(|id| HashMap::from([("user_id".to_string(), AttributeValue::S(id.clone()))]))
        .collect();
    let items = shared::dynamo::batch_get(
        db,
        &shared::tables::table("users"),
        keys,
        Some("user_id, display_name"),
    )
    .await?;
    let users = items.iter().filter_map(parse_public_user).collect();
    Ok(shared::dynamo::in_request_order(ids, users, |u| {
        u.user_id.as_str()
    }))
}

fn parse_public_user(item: &HashMap<String, AttributeValue>) -> Option<PublicUser> {
    Some(PublicUser {
        user_id: item.get("user_id")?.as_s().ok()?.clone(),
        display_name: item
            .get("display_name")
            .and_then(|v| v.as_s().ok())
            .cloned()
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(c: &[&str]) -> Vec<String> {
        c.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_used_or_missing_invite_is_a_client_error() {
        let c = codes(&["None", "ConditionalCheckFailed"]);
        assert_eq!(registration_outcome(Some(&c)), Outcome::InviteRejected);
    }

    #[test]
    fn a_conflict_on_either_item_is_retried() {
        let c = codes(&["None", "TransactionConflict"]);
        assert_eq!(registration_outcome(Some(&c)), Outcome::Conflict);
        let c = codes(&["TransactionConflict", "None"]);
        assert_eq!(registration_outcome(Some(&c)), Outcome::Conflict);
    }

    #[test]
    fn anything_else_is_a_server_error() {
        assert_eq!(registration_outcome(None), Outcome::Other);
        let c = codes(&["ThrottlingError", "None"]);
        assert_eq!(registration_outcome(Some(&c)), Outcome::Other);
    }
}
