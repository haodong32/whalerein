//! Resolve `SendMessage` attachment parts into one prompt delivery.
//!
//! The transport owns this step because only it holds the Access relay client,
//! the Host identity and the Hub data directory. The rules:
//!
//! * `uploaded_files` are fetched from the Access relay (which already verified
//!   the ciphertext digest), decrypted with the client's one-time key, and
//!   verified again against the declared plaintext digest and length;
//! * `inline_files` travel already decrypted in the request;
//! * `remote_refs` are canonicalized and must still exist;
//! * every local file is staged privately for the Agent and the Agent receives
//!   only the staged absolute path.
//!
//! Any failed part rejects the whole prompt before journal admission. A part is
//! never dropped silently, and no filename, path or content is logged.

use super::*;

/// One resolved attachment set for a durable `Send` payload.
pub(crate) struct ResolvedAttachments {
    pub files: Vec<crate::StagedFile>,
    pub remote_refs: Vec<crate::RemotePathRef>,
}

impl HostRouter {
    /// Decrypt, verify, stage and canonicalize every attachment of one send.
    ///
    /// Bounds were already validated by `map_operation`; this method only
    /// performs the I/O and the cryptographic checks it cannot do synchronously.
    pub(crate) async fn resolve_send_attachments(
        &self,
        send: &whalerein_proto::SendMessage,
    ) -> Result<ResolvedAttachments, (ErrorCode, String)> {
        let hub_data = self.hub.config().state_dir.clone();
        let session_id = send.session_id.clone();
        let mut files = Vec::with_capacity(send.uploaded_files.len() + send.inline_files.len());
        let mut remote_refs = Vec::with_capacity(send.remote_refs.len());

        for reference in &send.remote_refs {
            let path = crate::remote_fs::expand_path(&reference.path);
            let resolved =
                tokio::task::spawn_blocking(move || crate::remote_fs::resolve_existing_path(&path))
                    .await
                    .map_err(|_| (ErrorCode::Internal, "remote reference lookup failed".into()))?
                    .map_err(remote_reference_error)?;
            remote_refs.push(crate::RemotePathRef {
                path: path_string(&resolved.path),
                kind: match resolved.kind {
                    crate::remote_fs::RemoteEntryKindWire::Directory => {
                        crate::RemotePathKind::Directory
                    }
                    // An image is still a file reference on the wire: the Agent
                    // reads the path itself and decides how to present it.
                    crate::remote_fs::RemoteEntryKindWire::File
                    | crate::remote_fs::RemoteEntryKindWire::Image => crate::RemotePathKind::File,
                },
            });
        }

        if !send.uploaded_files.is_empty() {
            // A deployment without an Access relay object store cannot receive
            // uploaded files. Failing closed is mandatory: forwarding the rest
            // of the prompt would silently drop the user's file.
            let access = self.access().ok_or((
                ErrorCode::UnsupportedCapability,
                "attachment relay is not configured".into(),
            ))?;
            for uploaded in &send.uploaded_files {
                let object = uploaded.object.as_ref().ok_or((
                    ErrorCode::InvalidArgument,
                    "uploaded file reference is missing its object".into(),
                ))?;
                let reference = object.object.as_ref().ok_or((
                    ErrorCode::InvalidArgument,
                    "uploaded file reference is missing its relay object".into(),
                ))?;
                let ciphertext = access
                    .fetch_relay_object(reference, &self.identity)
                    .await
                    .map_err(relay_object_error)?;
                let mut plaintext = decrypt_uploaded(&object.key, &object.nonce, &ciphertext)
                    .ok_or((
                        ErrorCode::PayloadDigestMismatch,
                        "uploaded file could not be authenticated".into(),
                    ))?;
                if plaintext.len() as u64 != object.plaintext_bytes
                    || !plaintext_digest_matches(&plaintext, &object.plaintext_sha256)
                {
                    zeroize_plaintext(&mut plaintext);
                    return Err((
                        ErrorCode::PayloadDigestMismatch,
                        "uploaded file does not match its declared digest".into(),
                    ));
                }
                let staged = stage(
                    &hub_data,
                    &session_id,
                    &uploaded.name,
                    &uploaded.media_type,
                    &plaintext,
                );
                zeroize_plaintext(&mut plaintext);
                files.push(staged?);
            }
        }

        if !send.inline_files.is_empty() {
            for inline in &send.inline_files {
                files.push(stage(
                    &hub_data,
                    &session_id,
                    &inline.name,
                    &inline.media_type,
                    &inline.data,
                )?);
            }
        }

        Ok(ResolvedAttachments { files, remote_refs })
    }
}

fn decrypt_uploaded(key: &[u8], nonce: &[u8], ciphertext: &[u8]) -> Option<Vec<u8>> {
    let key: [u8; 32] = key.try_into().ok()?;
    if nonce.len() != 12 {
        return None;
    }
    // A wrong key, nonce or associated data is an authentication failure, not a
    // panic: `open_local` only reports a typed error.
    whalerein_crypto::open_local(&key, UPLOAD_AAD, nonce, ciphertext).ok()
}

fn plaintext_digest_matches(plaintext: &[u8], expected: &[u8]) -> bool {
    use sha2::Digest as _;
    if expected.len() != 32 {
        return false;
    }
    sha2::Sha256::digest(plaintext).as_slice() == expected
}

fn zeroize_plaintext(plaintext: &mut Vec<u8>) {
    use zeroize::Zeroize as _;
    plaintext.zeroize();
}

/// Stage one uploaded or inline part. `name`/`media_type` are display-only and
/// are sanitized inside the staging module.
fn stage(
    hub_data: &std::path::Path,
    session_id: &str,
    name: &str,
    media_type: &str,
    bytes: &[u8],
) -> Result<crate::StagedFile, (ErrorCode, String)> {
    crate::transport::staging::stage_bytes(hub_data, session_id, name, media_type, bytes)
        .map_err(staging_error)
}

fn staging_error(error: std::io::Error) -> (ErrorCode, String) {
    // The error text can contain a path on some platforms; never forward it.
    let _ = error.kind();
    (
        ErrorCode::Internal,
        "attachment could not be staged for the Agent".into(),
    )
}

fn relay_object_error(error: AccessError) -> (ErrorCode, String) {
    match error {
        // The envelope or the declared ciphertext length exceeded the Host
        // bound; that is deterministic, not a transient relay fault.
        AccessError::BodyTooLarge => (
            ErrorCode::PayloadTooLarge,
            "uploaded file exceeds the attachment bound".into(),
        ),
        // A length or digest disagreement means the relay object is not the one
        // the client sealed.
        AccessError::BodyMismatch | AccessError::InvalidBody => (
            ErrorCode::PayloadDigestMismatch,
            "relay object does not match its reference".into(),
        ),
        // The object is gone; the client has to upload it again.
        AccessError::Rejected { status: 404 } => (
            ErrorCode::NotFound,
            "uploaded file is no longer available".into(),
        ),
        AccessError::Rejected { .. } | AccessError::Transport(_) => (
            ErrorCode::Unavailable,
            "attachment relay is unavailable".into(),
        ),
    }
}

fn remote_reference_error(error: crate::remote_fs::RemoteFsError) -> (ErrorCode, String) {
    use crate::remote_fs::RemoteFsError;
    match error {
        RemoteFsError::NotFound => (
            ErrorCode::NotFound,
            "referenced path no longer exists".into(),
        ),
        RemoteFsError::PermissionDenied => (
            ErrorCode::Forbidden,
            "referenced path is not readable".into(),
        ),
        RemoteFsError::InvalidArgument => (
            ErrorCode::InvalidArgument,
            "referenced path is invalid".into(),
        ),
        RemoteFsError::Conflict | RemoteFsError::Io => (
            ErrorCode::Internal,
            "referenced path could not be resolved".into(),
        ),
    }
}
