//! Who may upload into which video. Pure, so every allow and deny path unit-tests without AWS.
//!
//! `video_id` and `s3_key` both arrive in the request body, so neither can prove ownership on its
//! own. The owner side of the comparison comes from the `videos` row (an authoritative lookup the
//! caller can't influence), and the caller side comes from the session token. Without this check any
//! logged-in user could upload into, and trigger a transcode over, someone else's video.

use shared::error::AppError;
use shared::video::VideoStatus;

/// The fields of a `videos` row that decide whether an upload into it is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadTarget {
    pub channel_id: String,
    pub status: VideoStatus,
}

/// Allow the upload only if the video exists, isn't a soft-deleted tombstone, and belongs to the
/// caller. A tombstone reads as not-found, matching how every other service treats it.
pub fn authorize_upload(caller: &str, target: Option<&UploadTarget>) -> Result<(), AppError> {
    let target = match target {
        Some(t) if t.status != VideoStatus::Deleted => t,
        _ => return Err(AppError::NotFound("video not found".to_string())),
    };
    if target.channel_id != caller {
        return Err(AppError::Forbidden("not the video owner".to_string()));
    }
    Ok(())
}

/// The raw-bucket prefix every object for `video_id` lives under. Initiate builds keys with it, and
/// the cascade delete reclaims `raw/{id}/` by the same rule.
pub fn raw_key_prefix(video_id: &str) -> String {
    format!("raw/{video_id}/")
}

/// The key passed to `/complete` must sit under the video's own prefix. Otherwise a caller who owns
/// video A could complete an upload stored under video B's prefix and have it transcoded as A.
pub fn check_key_belongs_to_video(video_id: &str, s3_key: &str) -> Result<(), AppError> {
    let prefix = raw_key_prefix(video_id);
    match s3_key.strip_prefix(&prefix) {
        Some(rest) if !rest.is_empty() => Ok(()),
        _ => Err(AppError::BadRequest(
            "s3_key does not belong to video_id".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(owner: &str, status: VideoStatus) -> UploadTarget {
        UploadTarget {
            channel_id: owner.to_string(),
            status,
        }
    }

    #[test]
    fn owner_may_upload_into_a_draft() {
        let t = target("alice", VideoStatus::Draft);
        assert!(authorize_upload("alice", Some(&t)).is_ok());
    }

    #[test]
    fn owner_may_reupload_a_failed_video() {
        let t = target("alice", VideoStatus::Failed);
        assert!(authorize_upload("alice", Some(&t)).is_ok());
    }

    #[test]
    fn non_owner_is_forbidden() {
        let t = target("alice", VideoStatus::Draft);
        assert!(matches!(
            authorize_upload("mallory", Some(&t)),
            Err(AppError::Forbidden(_))
        ));
    }

    #[test]
    fn missing_video_is_not_found() {
        assert!(matches!(
            authorize_upload("alice", None),
            Err(AppError::NotFound(_))
        ));
    }

    #[test]
    fn deleted_video_is_not_found_even_for_the_owner() {
        let t = target("alice", VideoStatus::Deleted);
        assert!(matches!(
            authorize_upload("alice", Some(&t)),
            Err(AppError::NotFound(_))
        ));
    }

    #[test]
    fn key_under_the_videos_prefix_is_accepted() {
        assert!(check_key_belongs_to_video("v1", "raw/v1/clip.mp4").is_ok());
    }

    #[test]
    fn key_under_another_videos_prefix_is_rejected() {
        assert!(matches!(
            check_key_belongs_to_video("v1", "raw/v2/clip.mp4"),
            Err(AppError::BadRequest(_))
        ));
    }

    #[test]
    fn key_sharing_only_a_string_prefix_is_rejected() {
        // `raw/v1` is a string prefix of `raw/v10/...`; the trailing slash keeps them apart.
        assert!(check_key_belongs_to_video("v1", "raw/v10/clip.mp4").is_err());
    }

    #[test]
    fn bare_prefix_with_no_object_name_is_rejected() {
        assert!(check_key_belongs_to_video("v1", "raw/v1/").is_err());
    }
}
