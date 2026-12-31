use std::io::ErrorKind;

use super::*;
use crate::api::image_input::{validate_message_images, validate_message_images_extended};
use crate::api::{Environment, MessageImage, OutgoingMessageAttachments};
use crate::app_state::LastSessionRef;
use crate::configuration::writer;

const DEFAULT_HOST: &str = "default-host.json";
const LAST_SESSION: &str = "last-session.json";
const STATE_DIRECTORY: &str = "state";

/// Persisted cold-launch routing state. Kept under Core's exclusive instance
/// data directory and written with the same atomic lock as the default Host.
fn last_session_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(STATE_DIRECTORY).join(LAST_SESSION)
}

impl Core {
    pub fn default_host(&self) -> CoreResult<Option<String>> {
        let path = self.data_dir().join(DEFAULT_HOST);
        match std::fs::read(path) {
            Ok(bytes) => {
                let host: String = serde_json::from_slice(&bytes)
                    .map_err(|_| CoreError::Config("default Host record is invalid".into()))?;
                if host.trim().is_empty() {
                    return Err(CoreError::Config("default Host record is invalid".into()));
                }
                Ok(Some(host))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(CoreError::Config("could not read default Host".into())),
        }
    }

    pub async fn select_default_host(&self, host: &str) -> CoreResult<()> {
        self.ensure_authorized_host(host)?;
        if self.instance.as_ref().is_some_and(|i| i.cloud.is_some()) {
            let _ = self.refresh_cloud_host_route(host).await;
        }
        // Only publish a target after its own authenticated query succeeds.
        self.runtime_snapshot(host).await?;
        self.set_default_host(host)
    }

    pub fn last_session(&self) -> CoreResult<Option<LastSessionRef>> {
        let path = last_session_path(self.data_dir());
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(CoreError::Config("could not read last session".into())),
        };
        let session: LastSessionRef = serde_json::from_slice(&bytes)
            .map_err(|_| CoreError::Config("last session record is invalid".into()))?;
        if session.host_id.trim().is_empty() || session.session_id.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(session))
    }

    pub fn set_last_session(&self, session: &LastSessionRef) -> CoreResult<()> {
        if session.host_id.trim().is_empty() || session.session_id.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "last session needs Host and session identity".into(),
            ));
        }
        self.ensure_instance_state()?;
        let directory = self.data_dir().join(STATE_DIRECTORY);
        std::fs::create_dir_all(&directory)
            .map_err(|_| CoreError::Config("could not create state directory".into()))?;
        let bytes = serde_json::to_vec(session)
            .map_err(|_| CoreError::Internal("could not encode last session".into()))?;
        let path = last_session_path(self.data_dir());
        let _lock = writer::ConfigLock::acquire(&writer::lock_path(&path))?;
        writer::write_atomically(&path, &bytes)?;
        Ok(())
    }

    pub fn clear_last_session(&self) -> CoreResult<()> {
        let path = last_session_path(self.data_dir());
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err(CoreError::Config("could not clear last session".into())),
        }
    }

    pub(crate) fn set_default_host(&self, host: &str) -> CoreResult<()> {
        self.ensure_instance_state()?;
        let bytes = serde_json::to_vec(host)
            .map_err(|_| CoreError::Internal("could not encode default Host".into()))?;
        let path = self.data_dir().join(DEFAULT_HOST);
        let _lock = writer::ConfigLock::acquire(&writer::lock_path(&path))?;
        writer::write_atomically(&path, &bytes)?;
        Ok(())
    }

    pub(crate) fn clear_default_host(&self) -> CoreResult<()> {
        let path = self.data_dir().join(DEFAULT_HOST);
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err(CoreError::Config("could not clear default Host".into())),
        }
    }

    pub async fn resolve_operation_host(&self, explicit: Option<&str>) -> CoreResult<String> {
        if let Some(host) = explicit {
            self.ensure_authorized_host(host)?;
            return Ok(host.to_owned());
        }
        if let Some(host) = self.default_host()? {
            self.ensure_authorized_host(&host)
                .map_err(|error| match error {
                    CoreError::NotFound(_) => CoreError::NotFound(
                        "default Host is no longer authorized; select a Host with --host".into(),
                    ),
                    error => error,
                })?;
            return Ok(host);
        }
        let hosts = self.inspect_regional_hosts().await?;
        let mut reachable = hosts
            .iter()
            .filter(|host| host.online && self.ensure_authorized_host(&host.host_id).is_ok());
        let Some(selected) = reachable.next() else {
            return Err(CoreError::Unavailable(
                "no online authorized Host; inspect host list or select --host".into(),
            ));
        };
        if reachable.next().is_some() {
            return Err(CoreError::Conflict(
                "multiple online Hosts; select one with --host".into(),
            ));
        }
        self.ensure_authorized_host(&selected.host_id)?;
        Ok(selected.host_id.clone())
    }

    /// Select a Host for one Agent catalog, requiring an explicit or default
    /// Host when multiple authorized Hosts are in the directory.
    pub async fn resolve_agent_host(&self, explicit: Option<&str>) -> CoreResult<String> {
        if explicit.is_some() || self.default_host()?.is_some() {
            return self.resolve_operation_host(explicit).await;
        }
        let hosts = self.inspect_regional_hosts().await?;
        let mut eligible = hosts
            .into_iter()
            .filter(|host| self.ensure_authorized_host(&host.host_id).is_ok());
        let selected = eligible.next().ok_or_else(|| {
            CoreError::Unavailable("no authorized Host; inspect host list or select --host".into())
        })?;
        if eligible.next().is_some() {
            return Err(CoreError::Conflict(
                "multiple Hosts; select one with --host".into(),
            ));
        }
        Ok(selected.host_id)
    }

    pub async fn operation_session_key(
        &self,
        explicit: Option<&str>,
        session: &str,
    ) -> CoreResult<SessionKey> {
        let host = self.resolve_operation_host(explicit).await?;
        SessionKey::new(host, session)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SendOperation {
    pub operation_id: String,
    pub target: SessionKey,
    pub receipt: Option<CommandHandle>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SendRecord {
    outcome: SendOperation,
    device_id: String,
    access_url: String,
    host_fingerprint: String,
    intent: String,
}

impl Core {
    fn operation_dir(&self) -> std::path::PathBuf {
        self.data_dir().join("send-operations")
    }

    pub(super) fn send_record_path(&self, id: &str) -> CoreResult<std::path::PathBuf> {
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(CoreError::InvalidInput("invalid operation ID".into()));
        }
        Ok(self.operation_dir().join(format!("{id}.json")))
    }

    fn read_send_record(&self, id: &str) -> CoreResult<SendRecord> {
        let path = self.send_record_path(id)?;
        let bytes = std::fs::read(path).map_err(|error| match error.kind() {
            ErrorKind::NotFound => CoreError::NotFound("send operation does not exist".into()),
            _ => CoreError::Config("could not read operation record".into()),
        })?;
        let record: SendRecord = serde_json::from_slice(&bytes)
            .map_err(|_| CoreError::Config("invalid operation record".into()))?;
        if record.outcome.operation_id != id {
            return Err(CoreError::Conflict("invalid operation identity".into()));
        }
        Ok(record)
    }

    fn write_send_record(&self, record: &SendRecord) -> CoreResult<()> {
        let bytes = serde_json::to_vec(record)
            .map_err(|_| CoreError::Internal("could not encode send operation".into()))?;
        writer::write_atomically(
            &self.send_record_path(&record.outcome.operation_id)?,
            &bytes,
        )?;
        Ok(())
    }

    pub fn send_operation(&self, id: &str) -> CoreResult<SendOperation> {
        Ok(self.read_send_record(id)?.outcome)
    }

    pub fn send_operations(&self) -> CoreResult<Vec<SendOperation>> {
        let files = match std::fs::read_dir(self.operation_dir()) {
            Ok(files) => files,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(CoreError::Config("could not list send operations".into())),
        };
        let mut outcomes = Vec::new();
        for entry in files {
            let entry = entry.map_err(|_| CoreError::Config("could not read operation".into()))?;
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let id = path
                    .file_stem()
                    .and_then(std::ffi::OsStr::to_str)
                    .ok_or_else(|| CoreError::Config("invalid operation filename".into()))?;
                outcomes.push(self.read_send_record(id)?.outcome);
            }
        }
        outcomes.sort_by(|left, right| left.operation_id.cmp(&right.operation_id));
        Ok(outcomes)
    }

    pub async fn submit_message_operation(
        &self,
        operation_id: &str,
        key: &SessionKey,
        text: &str,
        mode: DeliveryMode,
    ) -> CoreResult<SendOperation> {
        self.submit_message_operation_with_images(operation_id, key, text, mode, &[])
            .await
    }

    pub async fn submit_message_operation_with_images(
        &self,
        operation_id: &str,
        key: &SessionKey,
        text: &str,
        mode: DeliveryMode,
        images: &[MessageImage],
    ) -> CoreResult<SendOperation> {
        let mut images = images.to_vec();
        self.submit_message_payload(
            operation_id,
            key,
            text,
            mode,
            &mut images,
            &OutgoingMessageAttachments::default(),
        )
        .await
    }

    /// Submit one message together with the draft attachments Core retained.
    ///
    /// Photo/camera images travel through `SendMessage.images`. General local
    /// files are sealed locally and published as one Access relay object each in
    /// Cloud (relay) mode, or attached inline on the Direct/Standalone path
    /// within the tighter inline budget. Remote Host references are forwarded as
    /// zero-byte paths.
    pub async fn submit_message_operation_with_attachments(
        &self,
        operation_id: &str,
        key: &SessionKey,
        text: &str,
        mode: DeliveryMode,
        attachments: &OutgoingMessageAttachments,
    ) -> CoreResult<SendOperation> {
        let mut images = Vec::new();
        self.submit_message_payload(operation_id, key, text, mode, &mut images, attachments)
            .await
    }

    async fn submit_message_payload(
        &self,
        operation_id: &str,
        key: &SessionKey,
        text: &str,
        mode: DeliveryMode,
        images: &mut Vec<MessageImage>,
        attachments: &OutgoingMessageAttachments,
    ) -> CoreResult<SendOperation> {
        self.authorized_session(key)?;
        let (uploaded_files, inline_files) = self
            .prepare_attachment_parts(key, images, attachments)
            .await?;
        if attachments.is_empty() && uploaded_files.is_empty() && inline_files.is_empty() {
            // The plain CLI/legacy path keeps its original image bound.
            validate_message_images(images)?;
        } else {
            validate_message_images_extended(images)?;
        }
        if text.trim().is_empty()
            && images.is_empty()
            && uploaded_files.is_empty()
            && inline_files.is_empty()
            && attachments.remote_refs.is_empty()
        {
            return Err(CoreError::InvalidInput("message is empty".into()));
        }
        let remote_refs: Vec<whalerein_proto::RemoteFileRef> = attachments
            .remote_refs
            .iter()
            .map(|remote_ref| whalerein_proto::RemoteFileRef {
                path: remote_ref.path.clone(),
                kind: if remote_ref.directory {
                    whalerein_proto::RemoteEntryKind::Directory as i32
                } else {
                    whalerein_proto::RemoteEntryKind::File as i32
                },
            })
            .collect();
        let config = self.require_config()?;
        let path = self.send_record_path(operation_id)?;
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        digest.update(format!("{}\n{text}", mode.as_str_name()));
        for image in images.iter() {
            digest.update(image.media_type.as_bytes());
            digest.update([0]);
            digest.update(Sha256::digest(&image.data));
        }
        for remote_ref in &remote_refs {
            digest.update(remote_ref.path.as_bytes());
            digest.update((remote_ref.kind as u8).to_le_bytes());
        }
        for file in &uploaded_files {
            digest.update(file.name.as_bytes());
            digest.update([0]);
            digest.update(file.media_type.as_bytes());
            if let Some(object) = &file.object {
                digest.update(&object.plaintext_sha256);
            }
        }
        for file in &inline_files {
            digest.update(file.name.as_bytes());
            digest.update([0]);
            digest.update(file.media_type.as_bytes());
            digest.update(Sha256::digest(&file.data));
        }
        let intent = self
            .cache()?
            .send_intent_digest(&format!("{:x}", digest.finalize()));
        let mut record = SendRecord {
            outcome: SendOperation {
                operation_id: operation_id.to_owned(),
                target: key.clone(),
                receipt: None,
            },
            device_id: config.device_id,
            access_url: config.access_url,
            host_fingerprint: self.confirmed_host_fingerprint(&key.host_id)?,
            intent,
        };
        self.ensure_instance_state()?;
        let existing = {
            let _lock = writer::ConfigLock::acquire(&writer::lock_path(&path))?;
            match self.read_send_record(operation_id) {
                Ok(existing) => {
                    if existing.outcome.target != record.outcome.target
                        || existing.intent != record.intent
                    {
                        return Err(CoreError::Conflict(
                            "operation ID has different intent".into(),
                        ));
                    }
                    true
                }
                Err(CoreError::NotFound(_)) => {
                    self.write_send_record(&record)?;
                    false
                }
                Err(error) => return Err(error),
            }
        };
        if existing {
            return self.recover_send_operation(operation_id).await;
        }
        let payload = RequestPayload {
            payload: Some(whalerein_proto::request_payload::Payload::SendMessage(
                SendMessage {
                    session_id: key.session_id.clone(),
                    text: text.to_owned(),
                    delivery_mode: whalerein_proto::DeliveryMode::from(mode) as i32,
                    images: images
                        .iter()
                        .map(whalerein_proto::ImageInput::from)
                        .collect(),
                    remote_refs,
                    uploaded_files,
                    inline_files,
                },
            )),
        };
        record.outcome.receipt = Some(
            self.control_with_identity(
                &key.host_id,
                payload,
                Some(operation_id),
                Some(operation_id),
            )
            .await?,
        );
        let _lock = writer::ConfigLock::acquire(&writer::lock_path(&path))?;
        // A concurrent recovery may already have seen the terminal outcome.
        let existing = self.read_send_record(operation_id)?;
        if existing
            .outcome
            .receipt
            .as_ref()
            .is_some_and(|receipt| receipt.status.is_terminal())
        {
            return Ok(existing.outcome);
        }
        self.write_send_record(&record)?;
        Ok(record.outcome)
    }

    /// Read the staged local bytes and build the file attachment wire parts.
    ///
    /// Images are appended to `images`; non-image files become either relay
    /// objects (Cloud/relay deployments) or bounded inline files.
    async fn prepare_attachment_parts(
        &self,
        key: &SessionKey,
        images: &mut Vec<MessageImage>,
        attachments: &OutgoingMessageAttachments,
    ) -> CoreResult<(
        Vec<whalerein_proto::UploadedFileRef>,
        Vec<whalerein_proto::FileInput>,
    )> {
        if attachments.remote_refs.len() > 20 {
            return Err(CoreError::InvalidInput("too many remote references".into()));
        }
        let relay = self
            .instance
            .as_ref()
            .is_some_and(|instance| instance.cloud.is_some());
        let mut uploaded_files = Vec::new();
        let mut inline_files = Vec::new();
        let mut inline_total = 0u64;
        let mut file_count = 0usize;
        for local in &attachments.local {
            let data = std::fs::read(&local.staging_path).map_err(|_| {
                CoreError::InvalidInput("attachment staging file is missing".into())
            })?;
            if local.image || crate::api::is_image_media_type(&local.media_type) {
                images.push(MessageImage {
                    media_type: local.media_type.clone(),
                    name: local.name.clone(),
                    data,
                });
                continue;
            }
            file_count += 1;
            if file_count > crate::api::MAX_ATTACHMENT_FILES {
                return Err(CoreError::InvalidInput("too many file attachments".into()));
            }
            if data.len() as u64 > crate::api::MAX_RELAY_ATTACHMENT_BYTES {
                return Err(CoreError::payload_too_large(
                    "a file attachment exceeds the 15 MiB relay object bound",
                ));
            }
            if relay {
                let object = self
                    .publish_attachment_object(&key.host_id, &local.id, &data)
                    .await?;
                uploaded_files.push(whalerein_proto::UploadedFileRef {
                    object: Some(object),
                    media_type: local.media_type.clone(),
                    name: local.name.clone(),
                });
            } else {
                if data.len() as u64 > crate::api::MAX_INLINE_ATTACHMENT_BYTES {
                    return Err(CoreError::Unsupported);
                }
                inline_total = inline_total.saturating_add(data.len() as u64);
                if inline_total > crate::api::MAX_INLINE_ATTACHMENT_TOTAL_BYTES {
                    return Err(CoreError::payload_too_large(
                        "inline attachments exceed the 4 MiB budget",
                    ));
                }
                inline_files.push(whalerein_proto::FileInput {
                    media_type: local.media_type.clone(),
                    name: local.name.clone(),
                    data,
                });
            }
        }
        Ok((uploaded_files, inline_files))
    }

    /// Resolve the Host channel an attachment reservation is scoped to.
    ///
    /// Access rejects a relay reservation whose channel id is empty, so reuse the
    /// cached Host channel and only establish one on a cold start. The
    /// reservation then carries the same device/Host grant as the send it
    /// belongs to.
    pub(super) async fn attachment_channel_id(&self, host_id: &str) -> CoreResult<String> {
        if let Some(channel) = self.runtime.channel(host_id) {
            return Ok(channel.channel_id().to_owned());
        }
        Ok(self
            .ensure_channel_inner(host_id, false, None)
            .await?
            .channel
            .channel_id()
            .to_owned())
    }

    /// Seal one staged file and publish it as one Access relay object.
    async fn publish_attachment_object(
        &self,
        host_id: &str,
        part_id: &str,
        plaintext: &[u8],
    ) -> CoreResult<whalerein_proto::AttachmentObject> {
        use whalerein_proto::{AttachmentObject, PayloadReference, RelayObjectReserveRequest};
        let key_bytes: [u8; 32] = crate::util::random_bytes(32)
            .try_into()
            .map_err(|_| CoreError::Internal("attachment key generation failed".into()))?;
        let (nonce, ciphertext) =
            whalerein_crypto::seal_local(&key_bytes, crate::api::UPLOAD_OBJECT_AAD, plaintext)
                .map_err(|_| CoreError::Internal("attachment sealing failed".into()))?;
        let config = self.require_config()?;
        let channel_id = self.attachment_channel_id(host_id).await?;
        let reserve = RelayObjectReserveRequest {
            relay_version: crate::access::transport::RELAY_EPOCH_V6,
            host_id: host_id.to_owned(),
            device_id: config.device_id.clone(),
            session_id: self.cloud_session_id()?.unwrap_or_default(),
            channel_id,
            purpose: whalerein_proto::PayloadPurpose::AttachmentPart as i32,
            part_id: part_id.to_owned(),
            ciphertext_bytes: ciphertext.len() as u64,
            sha256: crate::util::sha256(&ciphertext).to_vec(),
            // A user can sit on the composer or retry a queued prompt after the
            // upload. Access keeps relay objects for its storage retention
            // window, while the reference still has to be live when the Host
            // fetches it, so bound the reference well above one send attempt.
            expires_at_unix_ms: crate::util::now_unix_ms() + 10 * 60_000,
            ..RelayObjectReserveRequest::default()
        };
        let access = self.access_client().await?;
        let object = access
            .publish_relay_object(&reserve, &ciphertext)
            .await
            .map_err(CoreError::from)?;
        Ok(AttachmentObject {
            object: Some(PayloadReference {
                object_id: object.object_id,
                owner_node_id: object.owner_node_id,
                ciphertext_bytes: object.ciphertext_bytes,
                sha256: object.sha256,
                expires_at_unix_ms: object.expires_at_unix_ms,
                purpose: object.purpose,
            }),
            key: key_bytes.to_vec(),
            nonce: nonce.to_vec(),
            plaintext_sha256: crate::util::sha256(plaintext).to_vec(),
            plaintext_bytes: plaintext.len() as u64,
        })
    }

    pub async fn recover_send_operation(&self, id: &str) -> CoreResult<SendOperation> {
        let mut record = self.read_send_record(id)?;
        let managed = self.cloud_session_id()?.is_some();
        let config = self.require_config()?;
        let host = &record.outcome.target.host_id;
        if config.device_id != record.device_id
            || (!managed && config.access_url != record.access_url)
            || !crate::pairing::fingerprints_match(
                &self.confirmed_host_fingerprint(host)?,
                &record.host_fingerprint,
            )
        {
            return Err(CoreError::Conflict(
                "operation belongs to a different regional authority".into(),
            ));
        }
        if record
            .outcome
            .receipt
            .as_ref()
            .is_some_and(|receipt| receipt.status.is_terminal())
        {
            if managed {
                // A saved result is still private to a currently authorized
                // Host and Device, even after a session or route changes.
                let access = self.access_client().await?;
                let listed = self
                    .settle(access.list_hosts().await.map_err(CoreError::from))
                    .await?;
                if !listed.iter().any(|listed| {
                    listed.host_id == *host
                        && crate::pairing::fingerprints_match(
                            &listed.fingerprint,
                            &record.host_fingerprint,
                        )
                }) {
                    return Err(CoreError::NotFound(
                        "Host grant could not be confirmed".into(),
                    ));
                }
            }
            return Ok(record.outcome);
        }
        // The operation id is not the Host journal's command id. A pending
        // command keeps both, so recovery must use that binding; the
        // request-id fallback only serves older records without one.
        let pending = self
            .pending_commands()?
            .into_iter()
            .find(|pending| pending.request_id == id);
        let receipt = match pending {
            Some(pending) => {
                // Recovery must not depend on the optional Access copy: after
                // an Access restart the WebSocket request lane does not exist
                // yet, while the durable Host journal remains authoritative
                // for a command that may have executed. Validate the pending
                // identity here and query the Host journal directly.
                if pending.host_id.is_empty()
                    || pending.device_id != record.device_id
                    || (!managed && pending.access_url != record.access_url)
                {
                    return Err(CoreError::Conflict(
                        "command recovery identity is unavailable for this profile".into(),
                    ));
                }
                // The journal is matched by request id alone, so a
                // substituted, legacy or cross-Host row could name a
                // different Host. Replaying its command id against the
                // recorded target would query the wrong Host's journal, so
                // refuse it before any I/O and leave a redacted diagnostic.
                if pending.host_id != record.outcome.target.host_id {
                    self.diagnostics.record_stage(
                        "core",
                        "send_operation_recovery",
                        "refused",
                        "host_mismatch",
                    );
                    return Err(CoreError::Conflict(
                        "command recovery target Host does not match the recorded send".into(),
                    ));
                }
                if !crate::pairing::fingerprints_match(
                    &pending.host_fingerprint,
                    &self.confirmed_host_fingerprint(&pending.host_id)?,
                ) {
                    return Err(CoreError::Conflict(
                        "command belongs to a different confirmed Host identity".into(),
                    ));
                }
                self.recover_command(host, &pending.request_id, &pending.command_id)
                    .await?
            }
            None => self.recover_command(host, id, id).await?,
        };
        let path = self.send_record_path(id)?;
        let _lock = writer::ConfigLock::acquire(&writer::lock_path(&path))?;
        record = self.read_send_record(id)?;
        if record
            .outcome
            .receipt
            .as_ref()
            .is_some_and(|receipt| receipt.status.is_terminal())
        {
            return Ok(record.outcome);
        }
        record.outcome.receipt = Some(receipt);
        self.write_send_record(&record)?;
        Ok(record.outcome)
    }
}

/// Proof-backed outcome of following one submitted message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SendReply {
    /// No association or settlement evidence yet.
    Pending,
    /// The Source associated the exact submission with a canonical message.
    Committed {
        reference: crate::history::MessageReference,
    },
    /// The owning active work waits for evidenced kinds.
    InputRequired {
        kinds: Vec<crate::api::types::InputKind>,
        operation: String,
        session: SessionKey,
    },
    /// Evidence cannot bind the submission to one reply.
    Uncertain,
}

/// Map one wire input kind. `Ok(None)` is the proto3 unspecified placeholder;
/// `Err(())` is a value this build does not know, which means the peer speaks a
/// newer contract.
fn input_kind(value: i32) -> Result<Option<crate::api::types::InputKind>, ()> {
    use crate::api::types::InputKind;
    use whalerein_proto::InputKind as Wire;
    match Wire::try_from(value).map_err(|_| ())? {
        Wire::InputApproval => Ok(Some(InputKind::Approval)),
        Wire::InputQuestion => Ok(Some(InputKind::Question)),
        Wire::InputOther => Ok(Some(InputKind::Other)),
        Wire::Unspecified => Ok(None),
    }
}

impl Core {
    pub async fn follow_send_operation(
        &self,
        mut operation: SendOperation,
        timeout: Duration,
    ) -> CoreResult<SendReply> {
        let follow = async {
            loop {
                let Some(receipt) = &operation.receipt else {
                    return Ok(SendReply::Uncertain);
                };
                let Some(message_id) = receipt.message_id.as_deref().filter(|id| !id.is_empty())
                else {
                    if receipt.status.is_terminal() {
                        return Ok(SendReply::Uncertain);
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    operation = self.recover_send_operation(&operation.operation_id).await?;
                    continue;
                };
                let target = &operation.target;
                let response = self
                    .query(
                        &target.host_id,
                        RequestPayload {
                            payload: Some(
                                whalerein_proto::request_payload::Payload::ReadMessageReply(
                                    whalerein_proto::ReadMessageReply {
                                        session_id: target.session_id.clone(),
                                        submitted_message_id: message_id.to_owned(),
                                    },
                                ),
                            ),
                        },
                    )
                    .await?;
                let Some(whalerein_proto::response_payload::Payload::MessageReply(reply)) =
                    response.payload
                else {
                    return Err(CoreError::ProtocolIncompatible);
                };
                if reply.session_id != target.session_id || reply.submitted_message_id != message_id
                {
                    return Err(CoreError::Security("message reply scope mismatch".into()));
                }
                match whalerein_proto::MessageReplyState::try_from(reply.state) {
                    Ok(whalerein_proto::MessageReplyState::MessageReplyCommitted) => {
                        let committed = reply.committed.as_ref().ok_or_else(|| {
                            CoreError::Security("committed reply has no reference".into())
                        })?;
                        let reference =
                            crate::history::MessageReference::from_committed(target, committed)?;
                        self.diagnostics.record_stage(
                            "core",
                            "send_reply_confirmed",
                            "confirmed",
                            "none",
                        );
                        return Ok(SendReply::Committed { reference });
                    }
                    Ok(whalerein_proto::MessageReplyState::MessageReplyInputRequired) => {
                        let mut kinds = Vec::new();
                        for raw in &reply.pending_input {
                            match input_kind(*raw) {
                                Ok(Some(kind)) => kinds.push(kind),
                                Ok(None) => {}
                                // An unknown enum value means the peer is
                                // newer. The wire compatibility policy requires
                                // an explicit upgrade error instead of
                                // degrading the evidenced input to "uncertain".
                                Err(()) => return Err(CoreError::ProtocolIncompatible),
                            }
                        }
                        if kinds.is_empty() {
                            return Ok(SendReply::Uncertain);
                        }
                        for _ in &kinds {
                            self.diagnostics.record_stage(
                                "core",
                                "send_input",
                                "required",
                                "input_required",
                            );
                        }
                        return Ok(SendReply::InputRequired {
                            kinds,
                            operation: operation.operation_id.clone(),
                            session: target.clone(),
                        });
                    }
                    Ok(whalerein_proto::MessageReplyState::MessageReplyPending) => {}
                    Ok(whalerein_proto::MessageReplyState::MessageReplyUncertain)
                    | Ok(whalerein_proto::MessageReplyState::Unspecified) => {
                        self.diagnostics.record_stage(
                            "core",
                            "send_reply_confirmed",
                            "unconfirmed",
                            "unknown",
                        );
                        return Ok(SendReply::Uncertain);
                    }
                    // An unknown enum value means the peer speaks a newer
                    // contract. Report the required upgrade instead of
                    // degrading the evidenced state to "uncertain".
                    Err(_) => return Err(CoreError::ProtocolIncompatible),
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        };
        match tokio::time::timeout(timeout, follow).await {
            Ok(Err(
                CoreError::UnknownResult
                | CoreError::Timeout
                | CoreError::HostOffline
                | CoreError::Unavailable(_),
            ))
            | Err(_) => {
                self.diagnostics.record_stage(
                    "core",
                    "send_reply_confirmed",
                    "unconfirmed",
                    "timeout",
                );
                Ok(SendReply::Uncertain)
            }
            Ok(result) => result,
        }
    }
}

/// Confirmed send reply together with an optional canonical content read.
///
/// The confirmation is retained even when the later read fails; callers must
/// never resubmit because content was unavailable.
#[derive(Debug)]
pub struct SendFollowUp {
    pub reply: SendReply,
    pub message: Option<crate::conversation::ConversationMessage>,
    pub read_error: Option<CoreError>,
}

impl SendFollowUp {
    pub fn is_confirmed(&self) -> bool {
        matches!(self.reply, SendReply::Committed { .. })
    }

    /// Stable redacted read-failure code, when content could not be read.
    pub fn read_error_code(&self) -> Option<&'static str> {
        self.read_error.as_ref().map(CoreError::code)
    }
}

impl Core {
    /// Follow a submitted message and, for a proven reference, read its
    /// canonical content through the same history interface within the
    /// remaining deadline. A failed read keeps the confirmation intact.
    pub async fn follow_send_operation_with_content(
        &self,
        operation: SendOperation,
        timeout: Duration,
    ) -> CoreResult<SendFollowUp> {
        let started = tokio::time::Instant::now();
        let reply = self.follow_send_operation(operation, timeout).await?;
        let SendReply::Committed { reference } = &reply else {
            return Ok(SendFollowUp {
                reply,
                message: None,
                read_error: None,
            });
        };
        let remaining = timeout.saturating_sub(started.elapsed());
        let read = if remaining.is_zero() {
            Err(CoreError::Timeout)
        } else {
            match tokio::time::timeout(remaining, self.history_message(reference)).await {
                Ok(result) => result,
                Err(_) => Err(CoreError::Timeout),
            }
        };
        match read {
            Ok(message) => {
                self.diagnostics
                    .record_stage("core", "send_reply_read", "succeeded", "none");
                Ok(SendFollowUp {
                    reply,
                    message: Some(message),
                    read_error: None,
                })
            }
            Err(error) => {
                self.diagnostics
                    .record_stage("core", "send_reply_read", "failed", error.code());
                Ok(SendFollowUp {
                    reply,
                    message: None,
                    read_error: Some(error),
                })
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ClientStatus {
    pub config: std::path::PathBuf,
    pub data_dir: std::path::PathBuf,
    pub service: ClientService,
    pub testing_environment: Option<&'static str>,
    pub instance_id: Option<String>,
    pub account_state: AccountState,
    pub remote_signout_pending: bool,
    pub default_host: Option<String>,
    pub device_access: DeviceAccess,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    NotApplicable,
    SignedOut,
    SignedIn,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceAccess {
    Unpaired,
    Ready,
    RevocationPending,
    Revoked,
    Unavailable,
    SignInRequired,
}

impl ClientStatus {
    /// Whether this client identity is authorized to query the Host directory.
    ///
    /// Returns `true` for `Ready` and transient `Unavailable` (so callers still
    /// attempt the read and surface transient errors instead of wiping paired
    /// Hosts), and `false` for genuine unpaired, signed-out, or revoked states.
    pub fn can_read_hosts(&self) -> bool {
        matches!(
            self.device_access,
            DeviceAccess::Ready | DeviceAccess::Unavailable
        )
    }
}

/// Internal switches for one status read.
///
/// [`Default`] is the authoritative read [`Core::status`] has always
/// performed: verify the retained Cloud App session against
/// `GET /api/v1/client/me` and probe the regional Host directory.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StatusOptions {
    /// Check the retained Cloud App session against `GET /api/v1/client/me`.
    pub verify_remote_account: bool,
    /// Probe the regional Host directory (`GET /v1/hosts`).
    pub probe_hosts: bool,
}

impl Default for StatusOptions {
    fn default() -> Self {
        Self {
            verify_remote_account: true,
            probe_hosts: true,
        }
    }
}

/// One status read plus the Host directory observed by the device-access probe.
///
/// The probed directory used to be dropped after the `default_host` membership
/// check, which forced the shell path to issue a second identical `/v1/hosts`
/// read. Returning it lets the projection layer settle and cache exactly one
/// read. `None` means the probe did not run (signed-out, unpaired, revoked, or
/// disabled through [`StatusOptions::probe_hosts`]) or did not succeed.
pub(crate) struct StatusReport {
    pub status: ClientStatus,
    pub probed_hosts: Option<Vec<HostInfo>>,
}

impl Core {
    /// Authoritative client status.
    ///
    /// Byte-identical to the historical read: remote Cloud account
    /// verification plus one regional Host probe.
    pub async fn status(&self) -> CoreResult<ClientStatus> {
        Ok(self.status_report(StatusOptions::default()).await?.status)
    }

    /// The status read used by the app-state projection layer.
    ///
    /// [`StatusOptions`] and [`StatusReport`] live in this crate-private module,
    /// which `app_state` cannot name, so the live backend passes the two
    /// decisions explicitly and reads the report's own fields.
    pub(crate) async fn status_report_for_shell(
        &self,
        verify_remote_account: bool,
        probe_hosts: bool,
    ) -> CoreResult<StatusReport> {
        self.status_report(StatusOptions {
            verify_remote_account,
            probe_hosts,
        })
        .await
    }

    /// One status read with the requested remote checks.
    ///
    /// The `/api/v1/client/me` verification and the regional `/v1/hosts` probe
    /// are independent, so they run concurrently and one read pays a single
    /// network round trip instead of one per check. The probe gate is decided
    /// from local state before either starts, and a verification that discovers
    /// a revoked session discards the probed directory.
    pub(crate) async fn status_report(&self, options: StatusOptions) -> CoreResult<StatusReport> {
        let client = self.client_config();
        // Whether there is a locally retained Cloud account whose remote
        // admission can still be checked. Standalone profiles never read it.
        let retained_cloud_account = matches!(client.service, ClientService::WhaleReinCloud)
            && self.account_status()?.is_some();
        // The two remote reads are independent, so decide the probe gate from
        // local state and start both together. A `/client/me` 401 discovered by
        // the verification discards the probed directory below, so the
        // observable result matches the sequential read exactly: signed-out and
        // revoked profiles report no directory. Starting them sequentially made
        // one foreground status read pay two RTTs (~250ms each on staging).
        let locally_signed_out =
            matches!(client.service, ClientService::WhaleReinCloud) && !retained_cloud_account;
        // Local admission evidence is read once for the probe gate and re-read
        // for the projection below, so a revocation landing during the remote
        // reads is still reported.
        let local_revocation = self.local_revocation_state()?;
        let probe_requested = options.probe_hosts
            && !locally_signed_out
            && !matches!(local_revocation, Some("revoked" | "revocation_pending"))
            && self.is_paired();
        let verify = async {
            if !(options.verify_remote_account && retained_cloud_account) {
                // Verified trap: this `/client/me` call is the only Cloud
                // App-session revocation detector in `status()`. A caller that
                // skips it must not read the locally retained session as proof
                // of admission. The authoritative revocation signal for that
                // cache-first path is the `/client/hosts` directory read, which
                // maps 401 to `AuthenticationRequired` after discarding the
                // session (`account/native.rs:1612-1637`) and which the
                // controller's Bootstrap performs. This path deliberately adds
                // no replacement detector of its own.
                return false;
            }
            let remote = tokio::time::timeout(Duration::from_secs(5), async {
                self.account_client(false).await?.status().await
            })
            .await;
            matches!(remote, Ok(Err(CoreError::AuthenticationRequired)))
        };
        let probe = async {
            if !probe_requested {
                return None;
            }
            tokio::time::timeout(Duration::from_secs(5), self.probe_regional_hosts())
                .await
                .ok()
        };
        let (signed_out, probe_result) = tokio::join!(verify, probe);
        let account_state = if matches!(client.service, ClientService::Standalone) {
            AccountState::NotApplicable
        } else if retained_cloud_account {
            if signed_out {
                self.runtime.disconnect_cloud_session();
                AccountState::SignedOut
            } else {
                AccountState::SignedIn
            }
        } else {
            AccountState::SignedOut
        };
        // A durable remote sign-out is retried only by a network-capable read.
        // A local read (cache-first Bootstrap Phase 1) must not perform network
        // I/O before its first publish: it keeps the pending state locally and
        // reports it through `remote_signout_pending` below, while the
        // authoritative/control pass owns the retry.
        if options.verify_remote_account && matches!(account_state, AccountState::SignedOut) {
            if let Ok(client) = self.account_client(false).await {
                client.retry_remote_signout().await?;
            }
        }
        let remote_signout_pending = matches!(client.service, ClientService::WhaleReinCloud)
            && crate::account::native::AccountClient::local_logout_pending(&self.options.secrets)?;
        let signed_out = matches!(account_state, AccountState::SignedOut);
        let default_host = if signed_out {
            None
        } else {
            self.default_host()?
        };
        let mut probed_hosts = None;
        let device_access = match (signed_out, self.local_revocation_state()?) {
            (true, _) => DeviceAccess::SignInRequired,
            (_, Some("revoked")) => DeviceAccess::Revoked,
            (_, Some("revocation_pending")) => DeviceAccess::RevocationPending,
            _ if !self.is_paired() => DeviceAccess::Unpaired,
            _ if !options.probe_hosts => {
                // A probe this caller disabled is reported exactly like an
                // unavailable one: a caller that disables it already holds
                // another authorized Host source (the cached directory).
                DeviceAccess::Unavailable
            }
            _ => {
                match probe_result {
                    Some(Ok(hosts)) => {
                        let default_host_present = default_host
                            .as_ref()
                            .is_none_or(|target| hosts.iter().any(|host| host.host_id == *target));
                        // Keep the probe result: the caller may settle and cache
                        // this exact directory instead of reading Access twice.
                        probed_hosts = Some(hosts);
                        if default_host_present {
                            DeviceAccess::Ready
                        } else {
                            DeviceAccess::Unavailable
                        }
                    }
                    Some(Err(error))
                        if matches!(account_state, AccountState::NotApplicable)
                            && (matches!(
                                error,
                                CoreError::Revoked | CoreError::RevokedRetentionUnverified
                            ) || error.device_authorization_lost()) =>
                    {
                        // A retained local profile means the service rejected
                        // admission but no Host-confirmed revocation (or explicit
                        // revoke/forget) has retired this enrollment yet.
                        if self.is_paired() {
                            DeviceAccess::RevocationPending
                        } else {
                            DeviceAccess::Revoked
                        }
                    }
                    _ => DeviceAccess::Unavailable,
                }
            }
        };
        Ok(StatusReport {
            status: ClientStatus {
                config: self.config_path().to_owned(),
                data_dir: self.configured_data_dir().to_owned(),
                service: client.service,
                testing_environment: match client.cloud_environment {
                    Some(Environment::Local) => Some("local"),
                    Some(Environment::Staging) => Some("staging"),
                    _ => None,
                },
                instance_id: self.instance_id()?,
                account_state,
                remote_signout_pending,
                default_host,
                device_access,
            },
            probed_hosts,
        })
    }

    /// Read the regional Host directory without modifying cached or local authorization state.
    ///
    /// A closed Access degrades to the last cached directory with `online=false`
    /// instead of failing the user-facing listing; authorization and revocation
    /// failures still propagate.
    pub async fn inspect_regional_hosts(&self) -> CoreResult<Vec<HostInfo>> {
        self.regional_hosts(true).await
    }

    /// Strict probe for the status view: a transport failure is reported as
    /// unavailable instead of degrading to the cached directory.
    async fn probe_regional_hosts(&self) -> CoreResult<Vec<HostInfo>> {
        self.regional_hosts(false).await
    }

    async fn regional_hosts(&self, degrade: bool) -> CoreResult<Vec<HostInfo>> {
        let access = self.access_client().await?;
        let (hosts, complete) = match access.inspect_hosts().await {
            Ok(listed) => listed,
            Err(error) => {
                let error = CoreError::from(error);
                if degrade
                    && (error.is_retryable_transport()
                        || matches!(error, CoreError::Unavailable(_)))
                {
                    let cached = self.hydrate_cached_hosts(self.sync_service()?.load_hosts()?);
                    return Ok(cached
                        .into_iter()
                        .map(|mut host| {
                            host.online = false;
                            host
                        })
                        .collect());
                }
                return Err(error);
            }
        };
        if !complete {
            return Err(CoreError::Unavailable(
                "regional Host listing is incomplete. Select a Host with --host.".into(),
            ));
        }
        Ok(hosts.into_iter().map(Into::into).collect())
    }

    /// Backfill configured Host identities and pinned fingerprints into a
    /// cached Host directory so cold-start projections derive stable
    /// fingerprint-backed `route_key`s before the first `/v1/hosts` response.
    pub(super) fn hydrate_cached_hosts(&self, mut cached: Vec<HostInfo>) -> Vec<HostInfo> {
        let Ok(config) = self.require_config() else {
            return cached;
        };
        if cached.is_empty() {
            let mut seen = std::collections::HashSet::new();
            if !config.host_id.is_empty() && seen.insert(config.host_id.clone()) {
                cached.push(HostInfo {
                    host_id: config.host_id.clone(),
                    fingerprint: config.host_fingerprint.clone().unwrap_or_default(),
                    online: false,
                    ..HostInfo::default()
                });
            }
            for (host_id, fingerprint) in &config.host_fingerprints {
                if seen.insert(host_id.clone()) {
                    cached.push(HostInfo {
                        host_id: host_id.clone(),
                        fingerprint: fingerprint.clone(),
                        online: false,
                        ..HostInfo::default()
                    });
                }
            }
            return cached;
        }
        for host in &mut cached {
            if host.fingerprint.is_empty() {
                if let Some(fp) = config
                    .host_fingerprints
                    .get(&host.host_id)
                    .filter(|fp| !fp.is_empty())
                {
                    host.fingerprint = fp.clone();
                } else if host.host_id == config.host_id {
                    if let Some(fp) = config.host_fingerprint.as_ref().filter(|fp| !fp.is_empty()) {
                        host.fingerprint = fp.clone();
                    }
                }
            }
        }
        cached
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::native::AccountScopeExt;
    use crate::api::test_support::{FakeAccess, MockRequest, MockResponse, MockServer};
    use crate::api::{MemorySecretStore, SignedInAccount};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn paired_instance() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        Core,
        FakeAccess,
        Arc<MemorySecretStore>,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("client.toml");
        Core::write_config(
            &path,
            &ClientConfig::new(ClientService::Standalone, "instance"),
        )
        .unwrap();
        let secrets = Arc::new(MemorySecretStore::new());
        let core = Core::open(&path, secrets.clone()).unwrap();
        let access = FakeAccess::start().await;
        core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        (directory, path, core, access, secrets)
    }

    /// Store one confirmed Host pin as configuration allows. Validation accepts
    /// both hex cases; only the identity matters.
    fn set_host_pin(core: &Core, pin: &str) {
        let mut config = core.current_config().unwrap();
        config.host_fingerprint = Some(pin.to_owned());
        core.config_store().save(&config).unwrap();
        *core.config.write().unwrap() = Some(config);
    }

    fn unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Which Cloud account state a [`cloud_shell_fixture`] starts from.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum AccountSeed {
        /// A retained verified session whose `/client/me` check succeeds.
        SignedIn,
        /// [`AccountSeed::SignedIn`] plus a pending push-registration journal.
        SignedInWithPendingPush,
        /// No retained session and no durable sign-out.
        SignedOut,
        /// No retained session, plus one queued remote sign-out to retry.
        PendingSignOut,
    }

    /// Outbound account-API requests observed by the fixture's TLS mock.
    #[derive(Default)]
    struct AccountCalls {
        /// `GET /api/v1/client/me` requests.
        me: AtomicUsize,
        /// `POST /api/v1/client/sessions/{id}/revoke` retries.
        sign_out_retries: AtomicUsize,
        /// Optional deterministic overlap proof for the concurrent status read.
        overlap: OverlapProbe,
        /// Optional hold on the push-registration `PUT`.
        push: PushHold,
    }

    /// Two-party in-flight proof for the concurrent status read.
    ///
    /// When armed, the fixture's `/api/v1/client/me` handler refuses to answer
    /// until the regional directory handler has already served a request. A
    /// sequential status read can never satisfy that (it does not issue the
    /// probe before `/client/me` answers), so the handler observes
    /// `me_saw_hosts_in_flight == false` instead of waiting forever.
    #[derive(Default)]
    struct OverlapProbe {
        armed: std::sync::atomic::AtomicBool,
        me_saw_hosts_in_flight: std::sync::atomic::AtomicBool,
    }

    /// Deterministic hold on the push-registration `PUT`: while armed the
    /// fixture keeps the round trip in flight until `release` is set, so a test
    /// can prove a shell read does not wait for the push outbox.
    #[derive(Default)]
    struct PushHold {
        armed: std::sync::atomic::AtomicBool,
        entered: std::sync::atomic::AtomicBool,
        release: std::sync::atomic::AtomicBool,
    }

    /// A paired Cloud profile whose account API is the only network surface
    /// under test: `/client/me` and the pending sign-out retry are TLS mocks
    /// that count calls, and the regional Access directory is the in-process
    /// fake (paired through a retained regional permit, so no Cloud permission
    /// call is needed).
    async fn cloud_shell_fixture(
        seed: AccountSeed,
    ) -> (
        tempfile::TempDir,
        Core,
        Arc<AccountCalls>,
        FakeAccess,
        MockServer,
    ) {
        use serde_json::json;

        let access = FakeAccess::start().await;
        let calls = Arc::new(AccountCalls::default());
        let me_counter = Arc::clone(&calls);
        let sign_out_counter = Arc::clone(&calls);
        let overlap = Arc::clone(&calls);
        let push_hold = Arc::clone(&calls);
        let directory_state = Arc::clone(&access.host);
        let (account, ca_pem) = MockServer::start_tls(Arc::new(move |request: MockRequest| {
            if request.path == "/api/v1/client/me" {
                me_counter.me.fetch_add(1, Ordering::SeqCst);
                if overlap.overlap.armed.load(Ordering::SeqCst) {
                    // Hold the verification until the regional probe has
                    // started: both remote reads must be in flight before
                    // either response is released.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    loop {
                        if directory_state.lock().expect("fake host").hosts_queries > 0 {
                            overlap
                                .overlap
                                .me_saw_hosts_in_flight
                                .store(true, Ordering::SeqCst);
                            break;
                        }
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
                let origin = format!("https://{}", request.headers["host"]);
                return MockResponse::json(
                    200,
                    &json!({
                        "state": "active",
                        "sessionId": "fixture-session-1",
                        "expiresAt": unix_now() + 3600,
                        "account": {
                            "id": "account",
                            "email": "",
                            "issuer": format!("{origin}/oidc"),
                            "subject": "fixture-subject",
                        },
                        "workspace": {"id": "fixture-workspace"},
                    }),
                );
            }
            if request.method == "POST"
                && request.path.starts_with("/api/v1/client/sessions/")
                && request.path.ends_with("/revoke")
            {
                sign_out_counter
                    .sign_out_retries
                    .fetch_add(1, Ordering::SeqCst);
                return MockResponse::json(200, &json!({"state": "revoked"}));
            }
            if request.method == "PUT" && request.path.ends_with("/push-token") {
                push_hold.push.entered.store(true, Ordering::SeqCst);
                if push_hold.push.armed.load(Ordering::SeqCst) {
                    // Hold the round trip open until the test releases it.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while !push_hold.push.release.load(Ordering::SeqCst) {
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
                return MockResponse::empty(204);
            }
            MockResponse::empty(404)
        }))
        .await;

        let directory = tempfile::tempdir().unwrap();
        let container = directory.path().join("container");
        std::fs::create_dir(&container).unwrap();
        let path = container.join("cloud.toml");
        Core::write_config(
            &path,
            &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
        )
        .unwrap();
        let backend = Arc::new(MemorySecretStore::new());
        let mut instance = Instance::open(&path).unwrap();
        let issuer = account.url().join("oidc").unwrap().to_string();
        {
            let definition = &mut instance.cloud.as_mut().unwrap().definition;
            definition.api_origin = Some(account.url().to_string());
            definition.issuer = Some(issuer.clone());
        }
        instance.ca_pem = Some(ca_pem);
        let instance = Arc::new(instance);
        let secrets = Arc::new(InstanceSecrets {
            backend,
            instance: Arc::clone(&instance),
        });
        let core = Core::from_parts(
            CoreOptions {
                data_dir: instance.runtime_dir(),
                secrets: secrets.clone(),
            },
            None,
            Some(Arc::clone(&instance)),
            Arc::default(),
            None,
        );
        core.ensure_instance_state().unwrap();
        let device_id = core.device_identity().unwrap().device_id.clone();
        let signed_in = SignedInAccount {
            account: crate::api::AccountIdentity {
                id: "account".into(),
                email: String::new(),
                issuer: issuer.clone(),
                subject: "fixture-subject".into(),
            },
            workspace: crate::api::AccountWorkspace {
                id: "fixture-workspace".into(),
            },
        };
        let account_scope = format!("{issuer}\nfixture-subject\nfixture-workspace");
        match seed {
            AccountSeed::SignedIn | AccountSeed::SignedInWithPendingPush => {
                instance.bind_account(&signed_in.scope()).unwrap();

                let access_origin = access.url().as_str().trim_end_matches('/').to_owned();
                let now = unix_now();
                let mut permissions = serde_json::Map::new();
                permissions.insert(
                    access_origin.clone(),
                    json!({
                        "region": "fixture-region",
                        "revision": 1,
                        "accessOrigin": access_origin,
                        "expiresAt": now + 3600,
                        "permit": "fixture-permit",
                        "renewAfter": now + 3600,
                    }),
                );
                let mut state = json!({
                    "active": {
                        "id": "fixture-session-1",
                        "credential": "fixture-credential",
                        "revocation": "fixture-revocation",
                        "expires": now + 3600,
                        "verified": {
                            "account": {
                                "id": "account",
                                "email": "",
                                "issuer": issuer,
                                "subject": "fixture-subject",
                            },
                            "workspace": {"id": "fixture-workspace"},
                        },
                        "regional": {
                            "id": "fixture-session-1",
                            "device_id": device_id,
                            "permissions": permissions,
                        },
                        "proof_key": "fixture-proof-key",
                    },
                    "attempt": null,
                    "logouts": [],
                });
                if matches!(seed, AccountSeed::SignedInWithPendingPush) {
                    // A durable registration whose Cloud round trip has not
                    // settled yet: the shell read must not wait for it.
                    state["push"] = json!({
                        "revision": 1,
                        "registration": {
                            "platform": "ios",
                            "bundle_id": "com.whalerein.ios",
                            "environment": "sandbox",
                            // Synthetic lowercase-hex fixture; never a real token.
                            "device_token": "aabbccddaabbccddaabbccddaabbccdd",
                            "preferences": {
                                "alerts_enabled": true,
                                "approvals_enabled": true,
                                "completion_enabled": false,
                                "live_activities_enabled": true,
                            },
                        },
                        "registration_pending": true,
                        "account_scope": account_scope,
                    });
                }
                secrets
                    .save("cloud-app-session", &serde_json::to_vec(&state).unwrap())
                    .unwrap();
            }
            AccountSeed::SignedOut => {
                // No account-state secret at all: the profile is signed out
                // and has nothing to retry remotely.
            }
            AccountSeed::PendingSignOut => {
                // A locally ended session whose remote revoke has not been
                // confirmed yet: the durable retry queue is non-empty.
                let state = json!({
                    "active": null,
                    "attempt": null,
                    "logouts": [{
                        "id": "fixture-session-pending",
                        "revocation": "fixture-revocation",
                    }],
                });
                secrets
                    .save("cloud-app-session", &serde_json::to_vec(&state).unwrap())
                    .unwrap();
            }
        }

        let config = PersistedConfig::new(
            access.url().to_string(),
            Some(access.ws_url()),
            "host-1".into(),
            device_id,
        );
        core.config_store().save(&config).unwrap();
        *core.config.write().unwrap() = Some(config);
        (directory, core, calls, access, account)
    }

    #[test]
    fn operation_directory_failures_are_reported_not_treated_as_empty() {
        let directory = tempfile::tempdir().unwrap();
        let (core, _) = crate::api::core::test_support::core(directory.path());
        std::fs::write(core.operation_dir(), b"not a directory").unwrap();
        assert!(matches!(
            core.send_operations(),
            Err(CoreError::Config(message)) if message.contains("could not list send operations")
        ));
    }

    #[tokio::test]
    async fn default_host_record_rejects_malformed_or_unreadable_state() {
        let directory = tempfile::tempdir().unwrap();
        let (core, _) = crate::api::core::test_support::core(directory.path());
        assert_eq!(core.default_host().unwrap(), None);
        let path = directory.path().join(DEFAULT_HOST);
        std::fs::write(&path, b"{not a host").unwrap();
        assert!(matches!(
            core.default_host(),
            Err(CoreError::Config(message)) if message.contains("invalid")
        ));
        std::fs::write(&path, b"\"\"").unwrap();
        assert!(matches!(
            core.default_host(),
            Err(CoreError::Config(message)) if message.contains("invalid")
        ));
        std::fs::write(&path, b"\"host-1\"").unwrap();
        assert_eq!(core.default_host().unwrap().as_deref(), Some("host-1"));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            core.default_host(),
            Err(CoreError::Config(message)) if message.contains("could not read")
        ));
    }

    #[tokio::test]
    async fn last_session_is_validated_persisted_and_cleared() {
        let directory = tempfile::tempdir().unwrap();
        let (core, _) = crate::api::core::test_support::core(directory.path());
        assert_eq!(core.last_session().unwrap(), None);
        let missing = LastSessionRef {
            host_id: String::new(),
            session_id: "session".into(),
            title: "title".into(),
        };
        assert!(matches!(
            core.set_last_session(&missing),
            Err(CoreError::InvalidInput(_))
        ));
        let session = LastSessionRef {
            host_id: "host-1".into(),
            session_id: "session-1".into(),
            title: "Fix the build".into(),
        };
        core.set_last_session(&session).unwrap();
        assert!(directory.path().join("state/last-session.json").is_file());
        assert_eq!(core.last_session().unwrap(), Some(session));

        std::fs::write(
            directory.path().join("state/last-session.json"),
            b"{not valid",
        )
        .unwrap();
        assert!(matches!(
            core.last_session(),
            Err(CoreError::Config(message)) if message.contains("invalid")
        ));
        core.clear_last_session().unwrap();
        assert_eq!(core.last_session().unwrap(), None);
        core.clear_last_session().unwrap();
    }

    #[tokio::test]
    async fn send_operation_records_validate_identity_and_content() {
        let (_directory, _path, core, _access, _secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        assert!(matches!(
            core.send_record_path("short"),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(matches!(
            core.send_operation(&id),
            Err(CoreError::NotFound(_))
        ));
        let path = core.send_record_path(&id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{not json").unwrap();
        assert!(matches!(
            core.send_operation(&id),
            Err(CoreError::Config(message)) if message.contains("invalid operation record")
        ));

        let record = SendRecord {
            outcome: SendOperation {
                operation_id: Core::new_command_id(),
                target,
                receipt: None,
            },
            device_id: "device".into(),
            access_url: "https://access.test".into(),
            host_fingerprint: "fingerprint".into(),
            intent: "intent".into(),
        };
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(matches!(
            core.send_operation(&id),
            Err(CoreError::Conflict(message)) if message.contains("identity")
        ));

        std::fs::remove_file(&path).unwrap();
        std::fs::write(core.operation_dir().join("not-an-operation.json"), b"{}").unwrap();
        assert!(matches!(
            core.send_operations(),
            Err(CoreError::InvalidInput(_))
        ));
    }

    // A standalone profile whose cache is still empty must still present its
    // primary Host as offline instead of an empty directory.
    #[tokio::test]
    async fn a_degraded_directory_seeds_the_primary_host() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        core.cache().unwrap().put_hosts(&[]).unwrap();
        let mut config = core.current_config().unwrap();
        config.host_fingerprints.clear();
        core.config_store().save(&config).unwrap();
        access.server.stop();
        let hosts = core.inspect_regional_hosts().await.unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host_id, config.host_id);
        assert!(!hosts[0].online);
    }

    #[tokio::test]
    async fn operation_recovers_original_send_after_lost_receipt() {
        let (_directory, path, core, access, secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        access.host.lock().unwrap().drop_command_receipts = true;
        assert!(core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun,)
            .await
            .is_err());
        assert_eq!(access.host.lock().unwrap().commands_seen, 1);
        assert_eq!(core.send_operations().unwrap()[0].target, target);
        core.set_default_host("different-fixture-default").unwrap();
        drop(core);

        access.host.lock().unwrap().drop_command_receipts = false;
        let core = Core::open(&path, secrets).unwrap();
        let first = core.recover_send_operation(&id);
        let second = core.recover_send_operation(&id);
        let (first, second) = tokio::join!(first, second);
        let first = first.unwrap();
        assert_eq!(first.receipt, second.unwrap().receipt);
        assert_eq!(first.operation_id, id);
        assert_eq!(first.target, target);
        assert_eq!(
            core.default_host().unwrap().as_deref(),
            Some("different-fixture-default")
        );
        let reply = core
            .follow_send_operation(first, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(matches!(
            reply,
            SendReply::Committed { reference }
                if reference.message_id() == "message-1"
        ));
        assert!(matches!(
            core.submit_message_operation(
                &id,
                &target,
                "different fixture",
                DeliveryMode::EnqueueAfterRun
            )
            .await,
            Err(CoreError::Conflict(_))
        ));
        assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    }

    #[tokio::test]
    async fn committed_follow_resolves_the_canonical_message_through_history() {
        let (_directory, _path, core, _access, _secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        let sent = core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun)
            .await
            .unwrap();
        let followed = core
            .follow_send_operation_with_content(sent, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(followed.is_confirmed());
        assert!(followed.read_error_code().is_none());
        let message = followed.message.expect("canonical content");
        assert_eq!(message.message_id, "message-1");
        assert_eq!(crate::conversation::message_text(&message), "x");
        assert_eq!(core.send_operation(&id).unwrap().target, target);
    }

    #[tokio::test]
    async fn content_read_failure_keeps_the_confirmation_and_records_redacted_stages() {
        use crate::diagnostics::journal::CapturingSink;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("client.toml");
        Core::write_config(
            &path,
            &ClientConfig::new(ClientService::Standalone, "instance"),
        )
        .unwrap();
        let sink = Arc::new(CapturingSink::default());
        let core = Core::open_with_diagnostic_sink(
            &path,
            Arc::new(MemorySecretStore::new()),
            sink.clone(),
        )
        .unwrap();
        let access = FakeAccess::start().await;
        core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        let sent = core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun)
            .await
            .unwrap();
        access.host.lock().unwrap().history_messages.clear();
        let followed = core
            .follow_send_operation_with_content(sent, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(followed.is_confirmed());
        assert!(followed.message.is_none());
        assert_eq!(followed.read_error_code(), Some("not_found"));
        // Recovery never resubmits the message.
        assert_eq!(access.host.lock().unwrap().commands_seen, 1);
        let events = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(events.contains("send_reply_confirmed"));
        assert!(events.contains("send_reply_read"));
        assert!(events.contains("not_found"));
        // No body, token, locator, path or credential reaches diagnostics.
        assert!(!events.contains("fixture-input"));
        assert!(!events.contains("whr1."));
        assert!(!events.contains("locator:"));
        assert!(!events.contains("cache.sqlite3"));
    }

    #[tokio::test]
    async fn pending_input_reports_every_evidenced_kind_for_the_original_operation() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        let sent = core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun)
            .await
            .unwrap();
        {
            let mut host = access.host.lock().unwrap();
            host.message_reply_state =
                Some(whalerein_proto::MessageReplyState::MessageReplyInputRequired);
            host.message_reply_input = vec![
                whalerein_proto::InputKind::InputQuestion,
                whalerein_proto::InputKind::InputOther,
            ];
        }
        let reply = core
            .follow_send_operation(sent, Duration::from_secs(5))
            .await
            .unwrap();
        match reply {
            SendReply::InputRequired {
                kinds,
                operation,
                session,
            } => {
                assert_eq!(
                    kinds,
                    vec![
                        crate::api::InputKind::Question,
                        crate::api::InputKind::Other
                    ]
                );
                assert_eq!(operation, id);
                assert_eq!(session, target);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unknown_pending_input_kind_is_a_protocol_mismatch_for_send_follow() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        let sent = core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun)
            .await
            .unwrap();
        {
            let mut host = access.host.lock().unwrap();
            host.message_reply_state =
                Some(whalerein_proto::MessageReplyState::MessageReplyInputRequired);
            host.message_reply_input_raw = Some(vec![99]);
        }
        let error = core
            .follow_send_operation(sent, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "protocol_version_incompatible");
        assert_eq!(error.exit_code(), 9);
        assert_eq!(error.action(), "upgrade");
    }

    #[tokio::test]
    async fn an_unknown_message_reply_state_is_a_protocol_version_error() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        let sent = core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun)
            .await
            .unwrap();
        {
            let mut host = access.host.lock().unwrap();
            // A newer Host adds a reply state this build does not know.
            host.message_reply_state_raw = Some(99);
        }
        let error = core
            .follow_send_operation(sent, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "protocol_version_incompatible");
        assert_eq!(error.exit_code(), 9);
        assert_eq!(error.action(), "upgrade");
    }

    #[tokio::test]
    async fn an_unexpected_message_reply_payload_is_a_protocol_version_error() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        let sent = core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun)
            .await
            .unwrap();
        access.host.lock().unwrap().wrong_payload = true;
        let error = core
            .follow_send_operation(sent, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "protocol_version_incompatible");
        assert_eq!(error.exit_code(), 9);
        assert_eq!(error.action(), "upgrade");
    }

    #[tokio::test]
    async fn operation_record_failure_prevents_a_regional_send() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        std::fs::write(core.operation_dir(), b"fixture").unwrap();
        let error = core
            .submit_message_operation(
                &Core::new_command_id(),
                &target,
                "fixture-input",
                DeliveryMode::EnqueueAfterRun,
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "unreadable_config");
        assert_eq!(access.host.lock().unwrap().commands_seen, 0);
    }

    #[tokio::test]
    async fn operation_host_selection_keeps_explicit_host_when_other_evidence_fails() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        assert_eq!(core.resolve_operation_host(None).await.unwrap(), "host-1");

        core.set_default_host("stale-fixture-host").unwrap();
        let stale = core.resolve_operation_host(None).await.unwrap_err();
        assert!(matches!(stale, CoreError::NotFound(_)));
        assert!(stale.to_string().contains("--host"));

        std::fs::remove_file(core.data_dir().join(DEFAULT_HOST)).unwrap();
        let mut config = core.current_config().unwrap();
        config
            .host_fingerprints
            .insert("host-2".into(), config.host_fingerprint.clone().unwrap());
        core.config_store().save(&config).unwrap();
        *core.config.write().unwrap() = Some(config);
        {
            let mut host = access.host.lock().unwrap();
            host.extra_host = true;
            host.extra_host_online = false;
        }
        assert_eq!(core.resolve_operation_host(None).await.unwrap(), "host-1");
        assert!(matches!(
            core.resolve_agent_host(None).await,
            Err(CoreError::Conflict(_))
        ));
        assert_eq!(
            core.resolve_agent_host(Some("host-1")).await.unwrap(),
            "host-1"
        );
        access.host.lock().unwrap().extra_host_online = true;
        assert!(matches!(
            core.resolve_operation_host(None).await,
            Err(CoreError::Conflict(_))
        ));

        access.fail_hosts(true);
        assert!(core.resolve_operation_host(None).await.is_err());
        let target = core
            .operation_session_key(Some("host-1"), "session-1")
            .await
            .unwrap();
        assert_eq!(
            core.get_session(&target).await.unwrap().session_id,
            "session-1"
        );
        assert!(core.default_host().unwrap().is_none());
    }

    #[tokio::test]
    async fn instance_status_observes_regional_access_without_mutating_state() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        let expected = std::fs::read(core.data_dir().join(DEFAULT_HOST)).unwrap();
        let regional = core.config_store().load().unwrap();
        let account = core.status().await.unwrap();
        assert!(matches!(account.account_state, AccountState::NotApplicable));
        assert!(matches!(account.device_access, DeviceAccess::Ready));
        access.fail_hosts(true);
        let unavailable = core.status().await.unwrap();
        assert!(matches!(
            unavailable.device_access,
            DeviceAccess::Unavailable
        ));

        access.fail_hosts(false);
        access.revoke();
        let revoked = core.status().await.unwrap();
        // Service admission is lost, but this pairing was never locally
        // revoked: the retained profile is reported as pending confirmation.
        assert!(matches!(
            revoked.device_access,
            DeviceAccess::RevocationPending
        ));
        assert!(core.is_paired());
        assert_eq!(
            std::fs::read(core.data_dir().join(DEFAULT_HOST)).unwrap(),
            expected
        );
        assert_eq!(
            core.config_store().load().unwrap().unwrap().device_id,
            regional.unwrap().device_id,
        );
        assert!(core.local_revocation_state().unwrap().is_none());
    }

    #[tokio::test]
    async fn message_follow_reports_pending_input_and_deadline_for_the_original_send() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        let sent = core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun)
            .await
            .unwrap();
        access.host.lock().unwrap().message_reply_state =
            Some(whalerein_proto::MessageReplyState::MessageReplyInputRequired);
        let input = core
            .follow_send_operation(sent.clone(), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(matches!(
            input,
            SendReply::InputRequired { kinds, operation, session }
                if kinds == vec![crate::api::InputKind::Approval]
                    && operation == id
                    && session == target
        ));

        access.host.lock().unwrap().message_reply_state =
            Some(whalerein_proto::MessageReplyState::MessageReplyPending);
        let timed_out = core
            .follow_send_operation(sent.clone(), Duration::from_millis(50))
            .await
            .unwrap();
        assert!(matches!(timed_out, SendReply::Uncertain));
        assert_eq!(core.send_operation(&id).unwrap().target, target);
        assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    }
    // Recovering a detached operation must use the durable Host journal, not
    // an optional Access copy: after an Access restart there is no request
    // lane, which is exactly the CLI `operation recover` case.
    #[tokio::test]
    async fn operation_recovery_reads_the_host_journal() {
        let (_directory, path, core, access, secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let id = Core::new_command_id();
        access.host.lock().unwrap().drop_command_receipts = true;
        assert!(core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun)
            .await
            .is_err());
        assert_eq!(core.send_operations().unwrap().len(), 1);
        drop(core);

        access.host.lock().unwrap().drop_command_receipts = false;
        let reopened = Core::open(&path, secrets).unwrap();
        let recovered = reopened.recover_send_operation(&id).await.unwrap();
        assert_eq!(recovered.operation_id, id);
        assert_eq!(recovered.target, target);
        assert_eq!(
            recovered.receipt.as_ref().expect("receipt").status,
            crate::api::OnlineStatus::Succeeded
        );
        assert!(reopened.pending_commands().unwrap().is_empty());
    }

    // Config validation accepts uppercase hex pins, while pairing writes the
    // transcript's canonical lowercase fingerprint. A case-only pin change for
    // the same Host must not make an already-submitted operation unrecoverable.
    #[tokio::test]
    async fn pending_send_recovery_accepts_a_normalized_host_pin() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        let target = core.operation_session_key(None, "session-1").await.unwrap();
        let canonical = core.current_config().unwrap().host_fingerprint.unwrap();
        let uppercase = canonical.to_ascii_uppercase();
        set_host_pin(&core, &uppercase);

        let id = Core::new_command_id();
        access.host.lock().unwrap().drop_command_receipts = true;
        assert!(core
            .submit_message_operation(&id, &target, "fixture-input", DeliveryMode::EnqueueAfterRun)
            .await
            .is_err());
        let pending = core.pending_commands().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].host_fingerprint, uppercase);
        assert_eq!(core.send_operation(&id).unwrap().target, target);

        // The same Host identity is now stored in canonical lowercase (for
        // example after a fresh pairing/config refresh).
        set_host_pin(&core, &canonical);
        access.host.lock().unwrap().drop_command_receipts = false;
        let recovered = core.recover_send_operation(&id).await.unwrap();
        assert_eq!(recovered.operation_id, id);
        assert_eq!(recovered.target, target);
        assert_eq!(
            recovered.receipt.as_ref().expect("receipt").status,
            crate::api::OnlineStatus::Succeeded
        );
        assert!(core.pending_commands().unwrap().is_empty());
    }

    // A terminal managed send is still private to the authorized Host. An
    // uppercase legacy/manual pin names the same Host as Access's lowercase
    // directory fingerprint, so recovery must confirm the grant instead of
    // reporting it missing.
    #[tokio::test]
    async fn recovery_refuses_a_pending_journal_row_bound_to_another_host() {
        use crate::diagnostics::journal::CapturingSink;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("client.toml");
        Core::write_config(
            &path,
            &ClientConfig::new(ClientService::Standalone, "instance"),
        )
        .unwrap();
        let sink = Arc::new(CapturingSink::default());
        let core = Core::open_with_diagnostic_sink(
            &path,
            Arc::new(MemorySecretStore::new()),
            sink.clone(),
        )
        .unwrap();
        let access = FakeAccess::start().await;
        core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        let mut config = core.current_config().unwrap();
        let pin = config.host_fingerprint.clone().expect("pairing pin");
        // A second locally authorized Host makes the pending identity pass the
        // device/access/pin checks; only the Host id distinguishes it from the
        // recorded send target.
        config
            .host_fingerprints
            .insert("host-2".into(), pin.clone());
        core.config_store().save(&config).unwrap();
        *core.config.write().unwrap() = Some(config.clone());
        let target = SessionKey::new(config.host_id.clone(), "session-1").unwrap();
        let id = Core::new_command_id();
        core.write_send_record(&SendRecord {
            outcome: SendOperation {
                operation_id: id.clone(),
                target: target.clone(),
                receipt: None,
            },
            device_id: config.device_id.clone(),
            access_url: config.access_url.clone(),
            host_fingerprint: pin.clone(),
            intent: "fixture-intent".into(),
        })
        .unwrap();
        // The durable journal row for the same request id names another Host:
        // replaying its command id against the recorded target would query the
        // wrong Host's journal.
        core.cache()
            .unwrap()
            .record_command_intent(
                &id,
                "cmd-other-host",
                "host-2",
                &config.device_id,
                &config.access_url,
                &pin,
            )
            .unwrap();
        let before = access.host.lock().unwrap().commands_seen;
        let error = core
            .recover_send_operation(&id)
            .await
            .expect_err("a pending row for another Host must not be replayed");
        assert!(
            matches!(
                error,
                CoreError::Conflict(ref message)
                    if message.contains("does not match the recorded send")
            ),
            "unexpected recovery error: {error:?}"
        );
        assert_eq!(
            access.host.lock().unwrap().commands_seen,
            before,
            "recovery must not query a Host other than the recorded send target"
        );
        let events = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            events.contains("send_operation_recovery") && events.contains("host_mismatch"),
            "refused recovery must leave a diagnostic: {events}"
        );
        assert!(
            !events.contains("command_result_recovery"),
            "recovery must not query the recorded Host's journal for another Host's command: {events}"
        );
    }

    #[tokio::test]
    async fn managed_terminal_send_recovery_accepts_an_uppercase_pinned_host_fingerprint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("client.toml");
        Core::write_config(
            &path,
            &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
        )
        .unwrap();
        let backend = Arc::new(MemorySecretStore::new());
        let instance = Arc::new(Instance::open(&path).unwrap());
        let secrets = Arc::new(InstanceSecrets {
            backend: backend.clone(),
            instance: instance.clone(),
        });
        let core = Core::from_parts(
            CoreOptions {
                data_dir: instance.runtime_dir(),
                secrets: secrets.clone(),
            },
            None,
            Some(instance),
            Arc::default(),
            None,
        );
        core.ensure_instance_state().unwrap();
        let access = FakeAccess::start().await;
        let device_id = core.device_identity().unwrap().device_id.clone();
        let uppercase = access.fingerprint().to_ascii_uppercase();
        let mut config = PersistedConfig::new(
            access.url().to_string(),
            Some(access.ws_url()),
            "host-1".into(),
            device_id.clone(),
        );
        config.host_fingerprint = Some(uppercase.clone());
        core.config_store().save(&config).unwrap();
        *core.config.write().unwrap() = Some(config.clone());

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let session_id = "fixture-cloud-session";
        let origin = access.url().as_str().trim_end_matches('/').to_owned();
        // Seed a locally retained managed session with a fresh regional permit
        // for the configured Access origin, as login would leave it.
        let mut permissions = serde_json::Map::new();
        permissions.insert(
            origin.clone(),
            serde_json::json!({
                "region": "fixture-region",
                "revision": 1,
                "accessOrigin": origin,
                "expiresAt": now + 3600,
                "permit": "fixture-permit",
                "renewAfter": now + 3600,
            }),
        );
        let account_state = serde_json::json!({
            "active": {
                "id": session_id,
                "credential": "fixture-credential",
                "revocation": "fixture-revocation",
                "expires": now + 3600,
                "verified": {
                    "account": {
                        "id": "fixture-account",
                        "email": "",
                        "issuer": "https://issuer.fixture.test",
                        "subject": "fixture-subject",
                    },
                    "workspace": {"id": "fixture-workspace"},
                },
                "regional": {
                    "id": session_id,
                    "device_id": &device_id,
                    "permissions": permissions,
                },
                "proof_key": "fixture-proof-key",
            },
            "attempt": null,
            "logouts": [],
        });
        secrets
            .save(
                "cloud-app-session",
                &serde_json::to_vec(&account_state).unwrap(),
            )
            .unwrap();
        assert_eq!(
            core.cloud_session_id().unwrap().as_deref(),
            Some(session_id),
            "seeded managed session must be visible"
        );

        let target = SessionKey::new(config.host_id.clone(), "session-1").unwrap();
        let id = Core::new_command_id();
        let outcome = SendOperation {
            operation_id: id.clone(),
            target: target.clone(),
            receipt: Some(CommandHandle {
                request_id: id.clone(),
                command_id: id.clone(),
                status: crate::api::OnlineStatus::Succeeded,
                message_id: Some("message-1".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            }),
        };
        core.write_send_record(&SendRecord {
            outcome: outcome.clone(),
            device_id: config.device_id.clone(),
            access_url: config.access_url.clone(),
            host_fingerprint: uppercase.clone(),
            intent: "fixture-intent".into(),
        })
        .unwrap();

        let recovered = core.recover_send_operation(&id).await.unwrap();
        assert_eq!(recovered.operation_id, id);
        assert_eq!(recovered.target, target);
        assert_eq!(
            recovered.receipt.expect("receipt").status,
            crate::api::OnlineStatus::Succeeded
        );
    }

    // The authoritative status read probes `/v1/hosts` once and hands the
    // directory back instead of dropping it after the default-Host check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_default_status_read_probes_once_and_returns_the_directory() {
        let (_directory, core, calls, access, _account) =
            cloud_shell_fixture(AccountSeed::SignedIn).await;
        let report = core.status_report(StatusOptions::default()).await.unwrap();
        assert!(matches!(
            report.status.account_state,
            AccountState::SignedIn
        ));
        assert!(matches!(
            report.status.device_access,
            DeviceAccess::Ready | DeviceAccess::Unavailable
        ));
        assert_eq!(
            calls.me.load(Ordering::SeqCst),
            1,
            "the default read still verifies the retained Cloud session"
        );
        assert_eq!(
            access.host.lock().unwrap().hosts_queries,
            1,
            "one directory probe serves the whole status read"
        );
        let probed = report.probed_hosts.expect("probe result is returned");
        assert!(
            probed.iter().any(|host| host.host_id == "host-1"),
            "the probed directory names the paired Host: {probed:?}"
        );
    }

    // The remote account verification and the regional directory probe are
    // independent reads, so both must be in flight before either response is
    // released: a foreground status read then pays one network RTT, not two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_status_read_overlaps_the_account_verification_and_the_directory_probe() {
        let (_directory, core, calls, access, _account) =
            cloud_shell_fixture(AccountSeed::SignedIn).await;
        calls.overlap.armed.store(true, Ordering::SeqCst);
        let report = core.status_report(StatusOptions::default()).await.unwrap();
        assert!(
            calls.overlap.me_saw_hosts_in_flight.load(Ordering::SeqCst),
            "the /v1/hosts probe must already be in flight while /client/me is still waiting"
        );
        assert_eq!(
            calls.me.load(Ordering::SeqCst),
            1,
            "the overlap still performs exactly one verification"
        );
        assert_eq!(access.host.lock().unwrap().hosts_queries, 1);
        assert_eq!(
            report.probed_hosts.expect("probe result").len(),
            1,
            "the probed directory is still returned to the shell"
        );
        assert!(matches!(
            report.status.account_state,
            AccountState::SignedIn
        ));
    }

    // A skipped probe is reported exactly like an unavailable one and performs
    // no `/v1/hosts` read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_disabled_probe_reports_unavailable_without_a_directory_read() {
        let (_directory, core, calls, access, _account) =
            cloud_shell_fixture(AccountSeed::SignedIn).await;
        let report = core
            .status_report(StatusOptions {
                verify_remote_account: false,
                probe_hosts: false,
            })
            .await
            .unwrap();
        assert!(matches!(
            report.status.device_access,
            DeviceAccess::Unavailable
        ));
        assert!(report.probed_hosts.is_none());
        assert_eq!(calls.me.load(Ordering::SeqCst), 0);
        assert_eq!(access.host.lock().unwrap().hosts_queries, 0);
    }

    // The cache-first cold-start read removes the `/client/me` round trip while
    // an explicit remote verification keeps exactly one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cache_first_status_read_skips_client_me_that_explicit_verification_keeps() {
        let (_directory, core, calls, access, _account) =
            cloud_shell_fixture(AccountSeed::SignedIn).await;
        let cache_first = core
            .status_report(StatusOptions {
                verify_remote_account: false,
                probe_hosts: true,
            })
            .await
            .unwrap();
        assert!(matches!(
            cache_first.status.account_state,
            AccountState::SignedIn
        ));
        assert_eq!(
            calls.me.load(Ordering::SeqCst),
            0,
            "the cache-first read must not contact /api/v1/client/me"
        );
        assert_eq!(
            access.host.lock().unwrap().hosts_queries,
            1,
            "the cache-first read still probes the directory once"
        );
        assert!(cache_first.probed_hosts.is_some());

        let verified = core
            .status_report(StatusOptions {
                verify_remote_account: true,
                probe_hosts: false,
            })
            .await
            .unwrap();
        assert!(matches!(
            verified.status.account_state,
            AccountState::SignedIn
        ));
        assert_eq!(
            calls.me.load(Ordering::SeqCst),
            1,
            "an explicit remote verification performs exactly one /client/me call"
        );
        assert!(verified.probed_hosts.is_none());
    }

    // `RefreshCloudAccount` is the Cloud session-revocation detector that the
    // cache-first shell load no longer duplicates, so it must keep calling
    // `/api/v1/client/me` on every run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_cloud_account_still_verifies_the_session_against_client_me() {
        let (_directory, core, calls, _access, _account) =
            cloud_shell_fixture(AccountSeed::SignedIn).await;
        let account = core.refresh_account_status().await.unwrap();
        assert_eq!(account.account.id, "account");
        assert_eq!(calls.me.load(Ordering::SeqCst), 1);
        core.refresh_account_status().await.unwrap();
        assert_eq!(
            calls.me.load(Ordering::SeqCst),
            2,
            "the account refresh never serves a cached verification"
        );
    }

    // The probed directory is settled and cached once, so the projection can
    // read it back with no second `/v1/hosts` request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_probed_directory_is_persisted_for_the_cache_first_projection() {
        let (_directory, core, _calls, access, _account) =
            cloud_shell_fixture(AccountSeed::SignedIn).await;
        let report = core
            .status_report(StatusOptions {
                verify_remote_account: false,
                probe_hosts: true,
            })
            .await
            .unwrap();
        let probed = report.probed_hosts.expect("probe result");
        core.persist_hosts(probed).await.unwrap();
        assert_eq!(access.host.lock().unwrap().hosts_queries, 1);
        let cached = core.cached_hosts().await.unwrap();
        assert!(
            cached.iter().any(|host| host.host_id == "host-1"),
            "the persisted directory is readable without another Access call: {cached:?}"
        );
        assert_eq!(
            access.host.lock().unwrap().hosts_queries,
            1,
            "cached_hosts performs no network read"
        );
    }

    #[tokio::test]
    async fn cached_hosts_falls_back_to_configured_host_fingerprint_before_first_sync() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        assert_eq!(access.host.lock().unwrap().hosts_queries, 0);
        let cached = core.cached_hosts().await.unwrap();
        assert_eq!(
            cached.len(),
            1,
            "freshly paired profile must expose its configured Host before first /v1/hosts sync"
        );
        assert_eq!(cached[0].host_id, "host-1");
        assert!(
            !cached[0].fingerprint.is_empty(),
            "configured Host fallback must include pinned fingerprint so route_key matches Hub"
        );
        assert_eq!(access.host.lock().unwrap().hosts_queries, 0);
    }

    // End to end through the projection layer's live backend: a paired Cloud
    // profile performs exactly one `/v1/hosts` read per default shell load
    // (previously two), and the persisted directory then serves the local read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_live_cloud_shell_load_reads_the_host_directory_once() {
        let (_directory, core, calls, access, _account) =
            cloud_shell_fixture(AccountSeed::SignedIn).await;
        let backend = crate::app_state::live_backend(Arc::new(core));
        let shell = backend
            .load_shell_with(Default::default())
            .await
            .expect("authoritative Cloud shell load");
        assert_eq!(shell.hosts.len(), 1);
        assert_eq!(shell.hosts[0].host_id, "host-1");
        assert!(shell.signed_in);
        assert_eq!(shell.service, "whalerein_cloud");
        assert_eq!(shell.device_access, "ready");
        assert_eq!(
            access.host.lock().unwrap().hosts_queries,
            1,
            "the probe directory is persisted instead of read a second time"
        );
        assert_eq!(
            calls.me.load(Ordering::SeqCst),
            1,
            "the authoritative Cloud shell load still verifies /client/me once"
        );

        // The one persisted directory now serves the projection with no
        // additional Access call.
        let cached = backend
            .cached_hosts()
            .await
            .expect("cached hosts")
            .expect("a paired Cloud profile owns a host cache");
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].host_id, "host-1");
        assert_eq!(access.host.lock().unwrap().hosts_queries, 1);
    }

    // The public status API keeps the authoritative shape and performs the one
    // probe, never the old probe-plus-directory double read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn public_status_keeps_the_authoritative_single_probe() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        let status = core.status().await.unwrap();
        assert!(matches!(status.device_access, DeviceAccess::Ready));
        assert_eq!(
            access.host.lock().unwrap().hosts_queries,
            1,
            "status() probes the directory exactly once"
        );
    }

    // The authoritative shell read is also a push-outbox retry point, but it
    // must not wait for it: the retry runs in the background, so this snapshot
    // can still project the pending journal and the next read sees it settled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_authoritative_shell_load_does_not_wait_for_the_push_outbox() {
        let (_directory, core, calls, _access, _account) =
            cloud_shell_fixture(AccountSeed::SignedInWithPendingPush).await;
        calls.push.armed.store(true, Ordering::SeqCst);
        let core = Arc::new(core);
        let backend = crate::app_state::live_backend(Arc::clone(&core));

        // Deadline only guards a hang: the outbox stays blocked until this
        // block releases it, so a read that waited would never return. Keep it
        // generous so an instrumented coverage run is not mistaken for a wait.
        let shell = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            backend.load_shell_with(Default::default()),
        )
        .await
        .expect("the shell read must not await the push outbox")
        .expect("authoritative shell load");
        assert!(
            calls.push.entered.load(Ordering::SeqCst),
            "the push retry is already in flight in the background"
        );
        assert!(
            shell.push.sync_pending,
            "this snapshot may lag: the journal is still pending until the retry settles"
        );
        assert!(!shell.push.registration_ready);

        // Releasing the round trip converges the journal; the next read sees it.
        calls.push.release.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let status = core
                .push_registration_status()
                .await
                .expect("push projection");
            if status.registration_ready {
                assert!(!status.sync_pending);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the background push retry never settled the journal"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    // A signed-out Cloud profile performs no network read at all: no
    // `/client/me` (the session is absent) and no `/v1/hosts` probe.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_signed_out_cloud_shell_load_reads_nothing_over_the_network() {
        let (_directory, core, calls, access, _account) =
            cloud_shell_fixture(AccountSeed::SignedOut).await;
        let backend = crate::app_state::live_backend(Arc::new(core));
        let shell = backend
            .load_shell_with(Default::default())
            .await
            .expect("signed-out shell load");
        assert!(!shell.signed_in);
        assert!(shell.hosts.is_empty());
        assert_eq!(shell.account_state, "signed_out");
        assert_eq!(shell.device_access, "sign_in_required");
        assert_eq!(calls.me.load(Ordering::SeqCst), 0);
        assert_eq!(
            access.host.lock().unwrap().hosts_queries,
            0,
            "a signed-out profile never probes the Host directory"
        );
    }

    // A locally ended session with an unconfirmed remote sign-out is the one
    // signed-out state that used to make the local (cache-first) status read
    // perform network I/O. The local read must stay purely local and still
    // project the pending state; only an authoritative read owns the retry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_status_read_never_retries_a_pending_remote_sign_out() {
        let (_directory, core, calls, access, _account) =
            cloud_shell_fixture(AccountSeed::PendingSignOut).await;

        // Purely local read (Bootstrap Phase 1): no request of any kind.
        let local = core
            .status_report(StatusOptions {
                verify_remote_account: false,
                probe_hosts: false,
            })
            .await
            .unwrap();
        assert!(matches!(
            local.status.account_state,
            AccountState::SignedOut
        ));
        assert!(
            local.status.remote_signout_pending,
            "the local read still reports the durable pending sign-out"
        );
        assert_eq!(
            calls.sign_out_retries.load(Ordering::SeqCst),
            0,
            "a local read must not POST the pending sign-out"
        );
        assert_eq!(calls.me.load(Ordering::SeqCst), 0);
        assert_eq!(access.host.lock().unwrap().hosts_queries, 0);

        // The cache-first cold-start read skips `/client/me` but still probes
        // the directory; it must remain local for the account too.
        let cache_first = core
            .status_report(StatusOptions {
                verify_remote_account: false,
                probe_hosts: true,
            })
            .await
            .unwrap();
        assert!(matches!(
            cache_first.status.account_state,
            AccountState::SignedOut
        ));
        assert_eq!(
            calls.sign_out_retries.load(Ordering::SeqCst),
            0,
            "cache-first is still a local account read"
        );

        // The authoritative read owns the retry: exactly one POST, and the
        // confirmed revoke retires the pending state.
        let authoritative = core.status_report(StatusOptions::default()).await.unwrap();
        assert!(matches!(
            authoritative.status.account_state,
            AccountState::SignedOut
        ));
        assert_eq!(
            calls.sign_out_retries.load(Ordering::SeqCst),
            1,
            "an authoritative read retries the durable sign-out exactly once"
        );
        assert_eq!(calls.me.load(Ordering::SeqCst), 0);
        assert!(
            !authoritative.status.remote_signout_pending,
            "a confirmed remote revoke retires the pending state"
        );
    }

    #[tokio::test]
    async fn attachment_reservations_bind_the_real_host_channel() {
        let (_directory, _path, core, access, _secrets) = paired_instance().await;
        // Access rejects a relay reservation with an empty channel id, so the
        // first attachment upload must establish (or reuse) a real Host channel.
        let channel_id = core.attachment_channel_id("host-1").await.unwrap();
        assert!(
            !channel_id.is_empty(),
            "an attachment reservation needs a real channel id"
        );
        // A second upload reuses the cached channel instead of opening another.
        assert_eq!(
            core.attachment_channel_id("host-1").await.unwrap(),
            channel_id
        );
        let channel = core.ensure_channel("host-1", false).await.unwrap();
        assert_eq!(channel.channel_id(), channel_id);
        drop(access);
    }
}
