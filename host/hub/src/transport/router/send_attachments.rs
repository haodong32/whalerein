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

use futures_util::StreamExt as _;

/// Maximum number of uploaded relay files fetched, decrypted and staged
/// concurrently for one send.
///
/// The per-send file count is already bounded (`MAX_UPLOADED_FILES`), and this
/// cap keeps the number of in-flight relay requests and the transient memory
/// (ciphertext plus plaintext for each file) bounded while overlapping the
/// per-file round trips. Results are collected in `uploaded_files` order, so
/// the staged `files` order and the durable operation digest are unchanged.
pub(crate) const MAX_PARALLEL_ATTACHMENT_FETCHES: usize = 4;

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
        let remote_refs = resolve_remote_references(&send.remote_refs).await?;
        // Removes every file this resolution staged if any later part fails,
        // so a rejected prompt leaves nothing for the Agent to observe.
        let mut cleanup = StagedCleanup::default();

        if !send.uploaded_files.is_empty() {
            // A deployment without an Access relay object store cannot receive
            // uploaded files. Failing closed is mandatory: forwarding the rest
            // of the prompt would silently drop the user's file.
            let access = self.access().ok_or((
                ErrorCode::UnsupportedCapability,
                "attachment relay is not configured".into(),
            ))?;
            // Fetch, authenticate and stage the uploaded parts with bounded
            // concurrency. `buffered` yields results in input order, so an
            // early failure stops the sequence without dropping or reordering
            // any earlier part.
            let identity = self.identity.clone();
            let uploaded_files = send.uploaded_files.clone();
            {
                let uploads =
                    futures_util::stream::iter(uploaded_files.into_iter().map(|uploaded| {
                        let access = &access;
                        let identity = &identity;
                        let hub_data = &hub_data;
                        let session_id = &session_id;
                        let cleanup = &cleanup;
                        async move {
                            fetch_uploaded_file(
                                access, identity, hub_data, session_id, &uploaded, cleanup,
                            )
                            .await
                        }
                    }))
                    .buffered(MAX_PARALLEL_ATTACHMENT_FETCHES);
                tokio::pin!(uploads);
                while let Some(result) = uploads.next().await {
                    files.push(result?);
                }
            }
        }

        if !send.inline_files.is_empty() {
            for inline in &send.inline_files {
                let (staged, lease) = stage_owned(
                    &hub_data,
                    &session_id,
                    &inline.name,
                    &inline.media_type,
                    &inline.data,
                )?;
                cleanup.record(lease);
                files.push(staged);
            }
        }

        cleanup.disarm();
        Ok(ResolvedAttachments { files, remote_refs })
    }

    /// Reconstruct the exact resolved attachment metadata an N-1 Hub would
    /// have journaled for this wire send, without fetching uploaded ciphertext,
    /// creating staging directories or writing staged bytes.
    ///
    /// Used only to prove that a differently-digested journal row is the
    /// legacy `operation_digest` of this same resolved `Deliver` payload, so a
    /// retry after upgrade can recover the committed receipt even once the
    /// uploaded relay object has expired. Returns `None` when the wire request
    /// lacks the verified metadata or local path needed to reconstruct the
    /// payload exactly; the caller then falls back to normal resolution.
    pub(crate) async fn preview_legacy_resolved_attachments(
        &self,
        send: &whalerein_proto::SendMessage,
    ) -> Option<ResolvedAttachments> {
        let hub_data = &self.hub.config().state_dir;
        let session_id = send.session_id.as_str();
        let mut files = Vec::with_capacity(send.uploaded_files.len() + send.inline_files.len());
        for uploaded in &send.uploaded_files {
            let object = uploaded.object.as_ref()?;
            files.push(crate::transport::staging::preview_staged_file(
                hub_data,
                session_id,
                &uploaded.name,
                &uploaded.media_type,
                &object.plaintext_sha256,
            )?);
        }
        for inline in &send.inline_files {
            use sha2::Digest as _;
            let digest = sha2::Sha256::digest(&inline.data);
            files.push(crate::transport::staging::preview_staged_file(
                hub_data,
                session_id,
                &inline.name,
                &inline.media_type,
                &digest,
            )?);
        }
        // Remote references are canonicalized from the local filesystem (no
        // relay or staging side effect) exactly like normal resolution.
        let remote_refs = resolve_remote_references(&send.remote_refs).await.ok()?;
        Some(ResolvedAttachments { files, remote_refs })
    }
}

/// Ownership-tracked cleanup for every file staged by one attachment
/// resolution. Each staged file carries a lease in the staging module's
/// shared-owner registry: disarming commits the leases for an accepted send,
/// while a failed resolution releases only its own ownership and the registry
/// removes a path solely when no concurrent or earlier successful send still
/// owns it. Content-addressed paths shared by two overlapping identical sends
/// are therefore never deleted out from under the accepted send.
struct StagedCleanup {
    leases: Arc<Mutex<Vec<crate::transport::staging::StagedFileLease>>>,
    armed: bool,
}

impl Default for StagedCleanup {
    fn default() -> Self {
        Self {
            leases: Arc::new(Mutex::new(Vec::new())),
            armed: true,
        }
    }
}

impl StagedCleanup {
    fn record(&self, lease: crate::transport::staging::StagedFileLease) {
        self.leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(lease);
    }

    fn disarm(&mut self) {
        self.armed = false;
        let leases = std::mem::take(
            &mut *self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for mut lease in leases {
            lease.commit();
        }
    }
}

impl Drop for StagedCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Dropping the leases releases each ownership. The staging registry
        // deletes a path only when this was its last active owner, no owner
        // committed successfully, and the file did not pre-exist.
        let leases = std::mem::take(
            &mut *self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        drop(leases);
    }
}

/// Fetch, decrypt, verify and stage one uploaded file part.
async fn fetch_uploaded_file(
    access: &crate::transport::access::AccessClient,
    identity: &HostIdentity,
    hub_data: &std::path::Path,
    session_id: &str,
    uploaded: &whalerein_proto::UploadedFileRef,
    cleanup: &StagedCleanup,
) -> Result<crate::StagedFile, (ErrorCode, String)> {
    let object = uploaded.object.as_ref().ok_or((
        ErrorCode::InvalidArgument,
        "uploaded file reference is missing its object".into(),
    ))?;
    let reference = object.object.as_ref().ok_or((
        ErrorCode::InvalidArgument,
        "uploaded file reference is missing its relay object".into(),
    ))?;
    let ciphertext = access
        .fetch_relay_object(reference, identity)
        .await
        .map_err(relay_object_error)?;
    let mut plaintext = decrypt_uploaded(&object.key, &object.nonce, &ciphertext).ok_or((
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
    // The staging registry tracks every in-flight resolution that stages this
    // content-addressed path, so a failed duplicate never removes a file a
    // concurrent or earlier successful send still owns.
    let (staged, lease) = stage_owned(
        hub_data,
        session_id,
        &uploaded.name,
        &uploaded.media_type,
        &plaintext,
    )?;
    zeroize_plaintext(&mut plaintext);
    cleanup.record(lease);
    Ok(staged)
}

/// Canonicalize wire remote references into the resolved `Deliver` payload.
async fn resolve_remote_references(
    references: &[whalerein_proto::RemoteFileRef],
) -> Result<Vec<crate::RemotePathRef>, (ErrorCode, String)> {
    let mut remote_refs = Vec::with_capacity(references.len());
    for reference in references {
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
    Ok(remote_refs)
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

/// Stage one uploaded or inline part and return its cleanup ownership lease.
/// `name`/`media_type` are display-only and are sanitized inside the staging
/// module.
fn stage_owned(
    hub_data: &std::path::Path,
    session_id: &str,
    name: &str,
    media_type: &str,
    bytes: &[u8],
) -> Result<
    (
        crate::StagedFile,
        crate::transport::staging::StagedFileLease,
    ),
    (ErrorCode, String),
> {
    crate::transport::staging::stage_bytes_owned(hub_data, session_id, name, media_type, bytes)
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
