//! Client-side attachment bounds for the composer draft (Phase 2 Loop 3).
//!
//! These bounds are Core-owned policy: every shell asks the same questions
//! before staging a file or sending a prompt, so iOS, Android and the CLI
//! cannot disagree about what fits one submission.

use crate::app_state::error::{AppError, ErrorCode};
use crate::app_state::snapshot::{AppDraftLocalUpload, AppDraftRemoteRef};

// Bounds live with the Core API payload so the projection layer and the send
// path cannot drift apart.
pub(crate) use crate::api::is_image_media_type;
pub(crate) use crate::api::{
    MAX_ATTACHMENT_FILES as MAX_FILES, MAX_ATTACHMENT_IMAGES as MAX_IMAGES,
    MAX_ATTACHMENT_IMAGE_BYTES as MAX_IMAGE_BYTES,
    MAX_ATTACHMENT_IMAGE_TOTAL_BYTES as MAX_IMAGE_TOTAL_BYTES,
    MAX_RELAY_ATTACHMENT_BYTES as MAX_RELAY_FILE_BYTES,
};

/// Maximum remote Host references per prompt.
pub(crate) const MAX_REMOTE_REFS: usize = 20;

fn invalid_input() -> AppError {
    AppError::new(ErrorCode::InvalidInput)
}

fn payload_too_large() -> AppError {
    AppError::new(ErrorCode::PayloadTooLarge)
}

/// An upload travels as an image when its picker kind says so or its declared
/// media type is an image. The Files/document picker stages images as `File`
/// rows, so both staging and sending must use this one predicate; checking the
/// kind alone lets those rows bypass the image bounds until the send fails.
fn is_image_upload(upload: &AppDraftLocalUpload) -> bool {
    upload.kind.is_image() || is_image_media_type(&upload.media_type)
}

/// Validate one candidate staged upload against the current draft.
///
/// `uploads` is the draft without the candidate so re-staging the same path is
/// idempotent rather than double counted.
pub(crate) fn validate_staged_upload(
    uploads: &[AppDraftLocalUpload],
    candidate: &AppDraftLocalUpload,
) -> Result<(), AppError> {
    if candidate.staging_path.trim().is_empty() || candidate.name.trim().is_empty() {
        return Err(invalid_input());
    }
    if candidate.size_bytes == 0 {
        return Err(invalid_input());
    }
    let image = is_image_upload(candidate);
    let existing_images: Vec<&AppDraftLocalUpload> = uploads
        .iter()
        .filter(|upload| is_image_upload(upload))
        .collect();
    let existing_files: Vec<&AppDraftLocalUpload> = uploads
        .iter()
        .filter(|upload| !is_image_upload(upload))
        .collect();
    if image {
        if candidate.kind.is_image() && !is_image_media_type(&candidate.media_type) {
            return Err(invalid_input());
        }
        if existing_images.len() >= MAX_IMAGES {
            return Err(invalid_input());
        }
        if candidate.size_bytes > MAX_IMAGE_BYTES {
            return Err(payload_too_large());
        }
        let total: u64 = existing_images
            .iter()
            .map(|upload| upload.size_bytes)
            .sum::<u64>()
            .saturating_add(candidate.size_bytes);
        if total > MAX_IMAGE_TOTAL_BYTES {
            return Err(payload_too_large());
        }
    } else {
        if existing_files.len() >= MAX_FILES {
            return Err(invalid_input());
        }
        if candidate.size_bytes > MAX_RELAY_FILE_BYTES {
            return Err(payload_too_large());
        }
    }
    Ok(())
}

/// Validate one complete draft payload before submission.
pub(crate) fn validate_send_attachments(
    uploads: &[AppDraftLocalUpload],
    remote_refs: &[AppDraftRemoteRef],
) -> Result<(), AppError> {
    if remote_refs.len() > MAX_REMOTE_REFS {
        return Err(invalid_input());
    }
    if remote_refs.iter().any(|remote_ref| {
        remote_ref.full_path.trim().is_empty() || remote_ref.display_path.trim().is_empty()
    }) {
        return Err(invalid_input());
    }
    let mut images = 0usize;
    let mut image_bytes = 0u64;
    let mut files = 0usize;
    for upload in uploads {
        if upload.staging_path.trim().is_empty() {
            return Err(invalid_input());
        }
        if is_image_upload(upload) {
            images += 1;
            image_bytes = image_bytes.saturating_add(upload.size_bytes);
        } else {
            files += 1;
            if upload.size_bytes > MAX_RELAY_FILE_BYTES {
                return Err(payload_too_large());
            }
        }
    }
    if images > MAX_IMAGES || files > MAX_FILES {
        return Err(invalid_input());
    }
    if image_bytes > MAX_IMAGE_TOTAL_BYTES
        || uploads
            .iter()
            .filter(|upload| is_image_upload(upload))
            .any(|upload| upload.size_bytes > MAX_IMAGE_BYTES)
    {
        return Err(payload_too_large());
    }
    Ok(())
}

/// Append `incoming` references to `existing`, dropping duplicate Host paths.
///
/// Returns the number of appended references; the total is bounded so a shell
/// that keeps selecting paths cannot grow the draft without limit.
pub(crate) fn merge_remote_refs(
    existing: &mut Vec<AppDraftRemoteRef>,
    incoming: impl IntoIterator<Item = AppDraftRemoteRef>,
) -> usize {
    let mut appended = 0usize;
    for remote_ref in incoming {
        if remote_ref.full_path.trim().is_empty() {
            continue;
        }
        if existing.len() >= MAX_REMOTE_REFS {
            break;
        }
        if existing
            .iter()
            .any(|known| known.full_path == remote_ref.full_path)
        {
            continue;
        }
        existing.push(remote_ref);
        appended += 1;
    }
    appended
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::snapshot::{
        AppDraftLocalUploadKind, AppDraftUploadState, AppRemoteEntryKind,
    };

    fn upload(kind: AppDraftLocalUploadKind, size: u64, media_type: &str) -> AppDraftLocalUpload {
        AppDraftLocalUpload {
            id: "id".to_owned(),
            name: "file".to_owned(),
            media_type: media_type.to_owned(),
            size_bytes: size,
            kind,
            staging_path: "/tmp/staging/file".to_owned(),
            thumbnail_path: None,
            upload_state: AppDraftUploadState::Staged,
            error: None,
        }
    }

    fn remote_ref(path: &str) -> AppDraftRemoteRef {
        AppDraftRemoteRef {
            id: "r".to_owned(),
            host_name: "Host".to_owned(),
            display_path: path.to_owned(),
            full_path: path.to_owned(),
            kind: AppRemoteEntryKind::File,
        }
    }

    #[test]
    fn images_are_bounded_by_count_size_and_combined_bytes() {
        let image = AppDraftLocalUploadKind::Photo;
        assert!(validate_staged_upload(&[], &upload(image, 4 * 1024 * 1024, "image/jpeg")).is_ok());
        assert_eq!(
            validate_staged_upload(&[], &upload(image, 4 * 1024 * 1024 + 1, "image/jpeg"))
                .expect_err("oversized image"),
            AppError::new(ErrorCode::PayloadTooLarge)
        );
        let four = vec![upload(image, 1024, "image/png"); 4];
        assert!(validate_staged_upload(&four, &upload(image, 1024, "image/png")).is_ok());
        let five = vec![upload(image, 1024, "image/png"); 5];
        assert_eq!(
            validate_staged_upload(&five, &upload(image, 1024, "image/png"))
                .expect_err("sixth image"),
            AppError::new(ErrorCode::InvalidInput)
        );
        let heavy = vec![upload(image, 4 * 1024 * 1024, "image/png"); 2];
        assert_eq!(
            validate_staged_upload(&heavy, &upload(image, 1024, "image/png"))
                .expect_err("combined image bytes"),
            AppError::new(ErrorCode::PayloadTooLarge)
        );
        assert_eq!(
            validate_staged_upload(&[], &upload(image, 1024, "application/pdf"))
                .expect_err("image kind requires an image media type"),
            AppError::new(ErrorCode::InvalidInput)
        );
    }

    #[test]
    fn files_are_bounded_by_count_and_the_relay_object_limit() {
        let file = AppDraftLocalUploadKind::File;
        assert!(validate_staged_upload(
            &[],
            &upload(file, MAX_RELAY_FILE_BYTES, "application/pdf")
        )
        .is_ok());
        assert_eq!(
            validate_staged_upload(
                &[],
                &upload(file, MAX_RELAY_FILE_BYTES + 1, "application/pdf")
            )
            .expect_err("over the relay bound"),
            AppError::new(ErrorCode::PayloadTooLarge)
        );
        let five = vec![upload(file, 1, "text/plain"); 5];
        assert_eq!(
            validate_staged_upload(&five, &upload(file, 1, "text/plain")).expect_err("sixth file"),
            AppError::new(ErrorCode::InvalidInput)
        );
    }

    #[test]
    fn malformed_staged_uploads_are_rejected_before_transport() {
        let file = AppDraftLocalUploadKind::File;
        let mut empty_path = upload(file, 1, "text/plain");
        empty_path.staging_path = "  ".to_owned();
        assert_eq!(
            validate_staged_upload(&[], &empty_path).expect_err("path"),
            AppError::new(ErrorCode::InvalidInput)
        );
        let mut empty_name = upload(file, 1, "text/plain");
        empty_name.name.clear();
        assert!(validate_staged_upload(&[], &empty_name).is_err());
        let mut empty = upload(file, 0, "text/plain");
        empty.size_bytes = 0;
        assert!(validate_staged_upload(&[], &empty).is_err());
    }

    #[test]
    fn a_complete_payload_is_validated_before_submission() {
        let image = upload(AppDraftLocalUploadKind::Camera, 1024, "image/png");
        let file = upload(AppDraftLocalUploadKind::File, 1024, "text/plain");
        assert!(validate_send_attachments(&[image, file], &[remote_ref("/work/a")]).is_ok());
        let too_many = vec![remote_ref("/work/a"); MAX_REMOTE_REFS + 1];
        assert_eq!(
            validate_send_attachments(&[], &too_many).expect_err("remote ref count"),
            AppError::new(ErrorCode::InvalidInput)
        );
        let mut blank = remote_ref("/work/a");
        blank.display_path.clear();
        assert!(validate_send_attachments(&[], &[blank]).is_err());
    }

    #[test]
    fn remote_refs_are_deduplicated_and_bounded() {
        let mut refs = vec![remote_ref("/work/a")];
        assert_eq!(
            merge_remote_refs(
                &mut refs,
                vec![remote_ref("/work/a"), remote_ref("/work/b"), remote_ref("")]
            ),
            1
        );
        assert_eq!(refs.len(), 2);
        let mut full = (0..MAX_REMOTE_REFS)
            .map(|index| remote_ref(&format!("/work/{index}")))
            .collect::<Vec<_>>();
        assert_eq!(merge_remote_refs(&mut full, vec![remote_ref("/late")]), 0);
        assert_eq!(full.len(), MAX_REMOTE_REFS);
    }

    #[test]
    fn image_media_types_are_classified_by_the_mime_family() {
        assert!(is_image_media_type("image/png"));
        assert!(is_image_media_type("image/heic; charset=binary"));
        assert!(!is_image_media_type("application/pdf"));
        assert!(!is_image_media_type(""));
    }
}
