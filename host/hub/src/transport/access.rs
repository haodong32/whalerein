//! Host-origin calls to Access.
//!
//! These requests carry no bearer token: the Host signs the documented
//! `host-auth` message with the Ed25519 key it registered in `HostReady`.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;

use super::crypto::HostIdentity;
use crate::http_url::encoded_endpoint;

/// Wire value fixed by `proto/v1/whalerein.proto`. It now names one complete
/// attachment object, not one transfer part; the string must not change.
const ATTACHMENT_OBJECT_PURPOSE: &str = "PAYLOAD_PURPOSE_ATTACHMENT_PART";

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    #[error("access request failed: {0}")]
    Transport(String),
    #[error("access rejected the request ({status})")]
    Rejected { status: u16 },
    #[error("access returned an invalid body")]
    InvalidBody,
}

/// Classification of one provider-backed attachment verify.
///
/// `Found` is the only outcome that may serve a cached object. `Missing` and
/// `Mismatch` are definitive deaths: the Host deletes the old Access object and
/// the local row, then re-materializes. Transport and 5xx failures are errors so
/// the caller can fail closed after bounded retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    Found,
    Missing,
    Mismatch,
}

/// One Host-issued pairing invitation.
#[derive(Clone, PartialEq, Eq)]
pub struct Invitation {
    pub token: String,
    pub host_id: String,
    pub expires_at_unix_ms: i64,
    pub pairing_uri: String,
}

impl std::fmt::Debug for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invitation")
            .field("host_id", &self.host_id)
            .field("expires_at_unix_ms", &self.expires_at_unix_ms)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct AccessClient {
    base_url: String,
    http: reqwest::Client,
    provider_http: reqwest::Client,
}

fn json_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
}

impl AccessClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        let roots = super::ws::native_tls_roots();
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .use_preconfigured_tls(super::ws::hybrid_tls(roots.clone(), Vec::new()))
                .build()
                .expect("valid hybrid TLS client configuration"),
            provider_http: reqwest::Client::builder()
                .use_preconfigured_tls(super::ws::provider_tls(roots))
                .build()
                .expect("valid provider TLS client configuration"),
        }
    }

    pub(super) async fn revoke_device(
        &self,
        host_id: &str,
        device_id: &str,
        grant_id: &str,
        generation: i64,
        identity: &HostIdentity,
    ) -> Result<(), AccessError> {
        let signed_at = crate::util::now_unix_ms();
        let message = format!("whalerein/v1/host-auth|revoke|{host_id}|{device_id}|{grant_id}|{generation}|{signed_at}");
        let signature = identity.dual_signature(message.as_bytes());
        let response = self
            .http
            .post(encoded_endpoint(
                &self.base_url,
                &["v1", "hosts", host_id, "devices", device_id, "revocation"],
            ))
            .timeout(std::time::Duration::from_secs(10))
            .json(&serde_json::json!({
                "signedAtUnixMs": signed_at.to_string(),
                "signature": STANDARD.encode(signature.ed25519()),
                "pqSignature": STANDARD.encode(signature.ml_dsa65()),
                "grantId": grant_id,
                "grantGeneration": generation.to_string(),
            }))
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            return Err(AccessError::Rejected {
                status: response.status().as_u16(),
            });
        }
        Ok(())
    }

    /// Ask Access for one invitation bound to this Host.
    pub async fn create_pairing_invitation(
        &self,
        host_id: &str,
        identity: &HostIdentity,
    ) -> Result<Invitation, AccessError> {
        let signed_at = crate::util::now_unix_ms();
        let message = format!("whalerein/v1/host-auth|invitation|{host_id}||{signed_at}");
        let signature = identity.dual_signature(message.as_bytes());
        let body = serde_json::json!({
            "hostId": host_id,
            "signedAtUnixMs": signed_at,
            "signature": STANDARD.encode(signature.ed25519()),
                "pqSignature": STANDARD.encode(signature.ml_dsa65()),
        });
        let request = self
            .http
            .post(format!("{}/v1/pairing/invitations", self.base_url))
            .header("content-type", "application/json")
            .header("accept", "application/json");
        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            return Err(AccessError::Rejected {
                status: response.status().as_u16(),
            });
        }
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        invitation_from_json(&value)
    }
}

impl AccessClient {
    /// Publish an already spooled attachment file. The file is streamed for
    /// access-http and read in bounded parts for s3; the caller never loads
    /// the whole object into memory.
    ///
    /// `file` is the handle the spool wrote through, not a path, so no upload
    /// step reopens a replaceable path (SEC-8 TOCTOU).
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_attachment_file(
        &self,
        file: &std::fs::File,
        bytes_len: u64,
        sha256: &[u8],
        host_id: &str,
        device_id: &str,
        session_id: &str,
        channel_id: &str,
        attachment_object_key: &str,
        expires_at_unix_ms: i64,
        trace_id: &str,
        identity: &HostIdentity,
    ) -> Result<whalerein_proto::PayloadReference, AccessError> {
        use md5::Digest as _;
        const UPLOAD_PART_BYTES: usize = 8 * 1024 * 1024;
        // The caller owns the object lifetime. Access enforces its configured
        // retention and rejects an expiry beyond it; the Host must never
        // silently shorten a lifetime the metadata and cache row still carry.
        let expires_at = expires_at_unix_ms;
        let signature_message = |signed_at: i64| {
            format!(
                "whalerein/v1/host-auth|relay|reserve|6|{host_id}|{device_id}|{session_id}|{channel_id}|{ATTACHMENT_OBJECT_PURPOSE}|{attachment_object_key}|{bytes_len}|{}|{expires_at}|{signed_at}",
                hex::encode(sha256)
            )
        };
        let intent_file = file
            .try_clone()
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        let intents = tokio::task::spawn_blocking(move || {
            use std::io::{Read as _, Seek as _, SeekFrom};
            let mut file = intent_file;
            // The clone shares the writer's offset, which sits at EOF after
            // spooling. Rewind before the manifest pass or S3 receives an
            // empty part list and rejects the reservation.
            file.seek(SeekFrom::Start(0))
                .map_err(|error| AccessError::Transport(error.to_string()))?;
            let mut intents = Vec::new();
            let mut index = 0u32;
            loop {
                let mut buffer = vec![0u8; UPLOAD_PART_BYTES];
                let read = file
                    .read(&mut buffer)
                    .map_err(|error| AccessError::Transport(error.to_string()))?;
                if read == 0 {
                    break;
                }
                let mut md5 = md5::Md5::new();
                md5.update(&buffer[..read]);
                index += 1;
                intents.push(serde_json::json!({
                    "partNumber": index,
                    "partBytes": read,
                    "md5": STANDARD.encode(md5.finalize()),
                }));
            }
            Ok::<_, AccessError>(intents)
        })
        .await
        .map_err(|error| AccessError::Transport(error.to_string()))??;
        let reserve = |signed_at: i64, intents: &[serde_json::Value]| {
            serde_json::json!({
                "relayVersion": 6,
                "hostId": host_id,
                "deviceId": device_id,
                "sessionId": session_id,
                "channelId": channel_id,
                "purpose": ATTACHMENT_OBJECT_PURPOSE,
                // `partId` is the legacy wire field name for the object key.
                "partId": attachment_object_key,
                // N6/D8: the conversation scope lets Access fence every object
                // reserved for one session when that session is deleted.
                "attachmentScope": session_id,
                "ciphertextBytes": bytes_len,
                "sha256": STANDARD.encode(sha256),
                "expiresAtUnixMs": expires_at,
                "signedAtUnixMs": signed_at,
                "signature": URL_SAFE_NO_PAD.encode(identity.sign_authorization(signature_message(signed_at).as_bytes())),
                "partIntents": intents,
            })
        };
        let reserve_at = crate::util::now_unix_ms();
        let with_trace = |request: reqwest::RequestBuilder| {
            if trace_id.is_empty() {
                request
            } else {
                request.header("x-whalerein-trace-id", trace_id)
            }
        };
        let mut response = with_trace(
            self.http
                .post(format!("{}/v1/relay/objects", self.base_url))
                .header("content-type", "application/json")
                .header("WhaleRein-Attachment-Scope", session_id)
                .json(&reserve(reserve_at, &intents)),
        )
        .send()
        .await
        .map_err(|error| AccessError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            response = with_trace(
                self.http
                    .post(format!("{}/v1/relay/objects", self.base_url))
                    .header("content-type", "application/json")
                    .header("WhaleRein-Attachment-Scope", session_id)
                    .json(&reserve(reserve_at, &[])),
            )
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        }
        if !response.status().is_success() {
            return Err(AccessError::Rejected {
                status: response.status().as_u16(),
            });
        }
        let reservation: serde_json::Value = response
            .json()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        let object_id = reservation
            .get("objectId")
            .and_then(serde_json::Value::as_str)
            .ok_or(AccessError::InvalidBody)?;
        let owner_node_id = reservation
            .get("ownerNodeId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut completed = Vec::new();
        if let Some(parts) = reservation
            .get("uploadParts")
            .and_then(serde_json::Value::as_array)
            .filter(|p| !p.is_empty())
        {
            let mut offset = 0u64;
            for grant in parts {
                let length = grant
                    .get("partBytes")
                    .and_then(json_u64)
                    .ok_or(AccessError::InvalidBody)? as usize;
                let part_file = file
                    .try_clone()
                    .map_err(|error| AccessError::Transport(error.to_string()))?;
                let part = tokio::task::spawn_blocking(move || {
                    crate::transport::attachment_spool::read_part(&part_file, offset, length)
                })
                .await
                .map_err(|error| AccessError::Transport(error.to_string()))?
                .map_err(|error| AccessError::Transport(error.to_string()))?;
                let url = grant
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .ok_or(AccessError::InvalidBody)?;
                let mut request = self.provider_http.put(url);
                if let Some(headers) = grant.get("headers").and_then(serde_json::Value::as_array) {
                    for header in headers {
                        let name = header
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .ok_or(AccessError::InvalidBody)?;
                        let value = header
                            .get("value")
                            .and_then(serde_json::Value::as_str)
                            .ok_or(AccessError::InvalidBody)?;
                        request = request.header(name, value);
                    }
                }
                let response = request
                    .body(part)
                    .send()
                    .await
                    .map_err(|error| AccessError::Transport(error.to_string()))?;
                if !response.status().is_success() {
                    return Err(AccessError::Rejected {
                        status: response.status().as_u16(),
                    });
                }
                let etag = response
                    .headers()
                    .get(reqwest::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .ok_or(AccessError::InvalidBody)?
                    .to_string();
                completed.push(serde_json::json!({
                    "partNumber": grant.get("partNumber").and_then(json_u64),
                    "etag": etag,
                    "partBytes": length,
                }));
                offset += length as u64;
            }
            if offset != bytes_len {
                return Err(AccessError::InvalidBody);
            }
        } else {
            let upload_path = reservation
                .get("uploadPath")
                .and_then(serde_json::Value::as_str)
                .filter(|p| !p.is_empty())
                .ok_or(AccessError::InvalidBody)?;
            let upload_url = if upload_path.starts_with("http") {
                upload_path.to_string()
            } else {
                format!("{}{}", self.base_url, upload_path)
            };
            let upload_signed_at = crate::util::now_unix_ms();
            let message = format!(
                "whalerein/v1/host-auth|relay|upload|6|{object_id}|{bytes_len}|{}|{upload_signed_at}",
                hex::encode(sha256)
            );
            let signature = URL_SAFE_NO_PAD.encode(identity.sign_authorization(message.as_bytes()));
            let mut seekable = file
                .try_clone()
                .map_err(|error| AccessError::Transport(error.to_string()))?;
            // The intent pass read through a shared offset; rewind before
            // streaming the same handle as the request body.
            std::io::Seek::seek(&mut seekable, std::io::SeekFrom::Start(0))
                .map_err(|error| AccessError::Transport(error.to_string()))?;
            let file = tokio::fs::File::from_std(seekable);
            let mut request = self
                .http
                .put(upload_url)
                .header("WhaleRein-Relay-Epoch", "6")
                .header(
                    "WhaleRein-Host-Signed-At-Unix-Ms",
                    upload_signed_at.to_string(),
                )
                .header("WhaleRein-Host-Signature", signature)
                .header("WhaleRein-Host-Id", host_id)
                .header("WhaleRein-Device-Id", device_id)
                .header(reqwest::header::CONTENT_LENGTH, bytes_len.to_string());
            if !trace_id.is_empty() {
                request = request.header("x-whalerein-trace-id", trace_id);
            }
            let response = request
                .body(reqwest::Body::from(file))
                .send()
                .await
                .map_err(|error| AccessError::Transport(error.to_string()))?;
            if !response.status().is_success() {
                return Err(AccessError::Rejected {
                    status: response.status().as_u16(),
                });
            }
        }
        let finish_signed_at = crate::util::now_unix_ms();
        let finish_message = format!(
            "whalerein/v1/host-auth|relay|finish|6|{object_id}|{bytes_len}|{}|{finish_signed_at}",
            hex::encode(sha256)
        );
        let finish_signature =
            URL_SAFE_NO_PAD.encode(identity.sign_authorization(finish_message.as_bytes()));
        let mut request = self
            .http
            .post(format!(
                "{}/v1/relay/objects/{object_id}/finish",
                self.base_url
            ))
            .header("content-type", "application/json")
            .header("WhaleRein-Host-Id", host_id)
            .header("WhaleRein-Device-Id", device_id)
            .json(&serde_json::json!({
                "relayVersion": 6,
                "ciphertextBytes": bytes_len,
                "sha256": STANDARD.encode(sha256),
                "completedParts": completed,
                "signedAtUnixMs": finish_signed_at,
                "signature": finish_signature,
            }));
        if !trace_id.is_empty() {
            request = request.header("x-whalerein-trace-id", trace_id);
        }
        let response = request
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            return Err(AccessError::Rejected {
                status: response.status().as_u16(),
            });
        }
        Ok(whalerein_proto::PayloadReference {
            object_id: object_id.to_string(),
            owner_node_id,
            ciphertext_bytes: bytes_len,
            sha256: sha256.to_vec(),
            expires_at_unix_ms: expires_at,
            purpose: whalerein_proto::PayloadPurpose::AttachmentPart as i32,
        })
    }

    /// Build the ordered S3 part manifest for one in-memory ciphertext buffer.
    fn part_intents(bytes: &[u8]) -> Vec<serde_json::Value> {
        use md5::Digest as _;
        const UPLOAD_PART_BYTES: usize = 8 * 1024 * 1024;
        bytes
            .chunks(UPLOAD_PART_BYTES)
            .enumerate()
            .map(|(index, part)| {
                let mut md5 = md5::Md5::new();
                md5.update(part);
                serde_json::json!({
                    "partNumber": index + 1,
                    "partBytes": part.len(),
                    "md5": STANDARD.encode(md5.finalize()),
                })
            })
            .collect()
    }

    /// Upload reserved ciphertext bytes using whichever backend Access returned:
    /// direct signed S3 part PUTs (`uploadParts`) or node-scoped HTTP PUT
    /// (`uploadPath`). Returns the `completedParts` manifest for `/finish`.
    async fn upload_reserved_bytes(
        &self,
        reservation: &serde_json::Value,
        object_id: &str,
        bytes: &[u8],
        sha256: &[u8],
        identity: &HostIdentity,
    ) -> Result<Vec<serde_json::Value>, AccessError> {
        let mut completed = Vec::new();
        let upload_parts = reservation
            .get("uploadParts")
            .and_then(serde_json::Value::as_array)
            .filter(|parts| !parts.is_empty());
        if let Some(parts) = upload_parts {
            let mut offset = 0usize;
            for grant in parts {
                let length = grant
                    .get("partBytes")
                    .and_then(json_u64)
                    .ok_or(AccessError::InvalidBody)? as usize;
                let end = offset.checked_add(length).ok_or(AccessError::InvalidBody)?;
                let part = bytes.get(offset..end).ok_or(AccessError::InvalidBody)?;
                let url = grant
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .ok_or(AccessError::InvalidBody)?;
                let mut request = self.provider_http.put(url);
                if let Some(headers) = grant.get("headers").and_then(serde_json::Value::as_array) {
                    for header in headers {
                        let name = header
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .ok_or(AccessError::InvalidBody)?;
                        let value = header
                            .get("value")
                            .and_then(serde_json::Value::as_str)
                            .ok_or(AccessError::InvalidBody)?;
                        request = request.header(name, value);
                    }
                }
                let response = request
                    .body(part.to_vec())
                    .send()
                    .await
                    .map_err(|error| AccessError::Transport(error.to_string()))?;
                if !response.status().is_success() {
                    return Err(AccessError::Rejected {
                        status: response.status().as_u16(),
                    });
                }
                let etag = response
                    .headers()
                    .get(reqwest::header::ETAG)
                    .and_then(|value| value.to_str().ok())
                    .ok_or(AccessError::InvalidBody)?
                    .to_string();
                completed.push(serde_json::json!({
                    "partNumber": grant.get("partNumber").and_then(json_u64),
                    "etag": etag,
                    "partBytes": length,
                }));
                offset = end;
            }
            if offset != bytes.len() {
                return Err(AccessError::InvalidBody);
            }
        } else {
            let upload_path = reservation
                .get("uploadPath")
                .and_then(serde_json::Value::as_str)
                .filter(|path| !path.is_empty())
                .ok_or(AccessError::InvalidBody)?;
            let upload_url = if upload_path.starts_with("http") {
                upload_path.to_string()
            } else {
                format!("{}{}", self.base_url, upload_path)
            };
            let upload_signed_at = crate::util::now_unix_ms();
            let upload_message = format!(
                "whalerein/v1/host-auth|relay|upload|6|{object_id}|{}|{}|{upload_signed_at}",
                bytes.len(),
                hex::encode(sha256)
            );
            let upload_signature =
                URL_SAFE_NO_PAD.encode(identity.sign_authorization(upload_message.as_bytes()));
            let response = self
                .http
                .put(upload_url)
                .header("WhaleRein-Relay-Epoch", "6")
                .header(
                    "WhaleRein-Host-Signed-At-Unix-Ms",
                    upload_signed_at.to_string(),
                )
                .header("WhaleRein-Host-Signature", upload_signature)
                .body(bytes.to_vec())
                .send()
                .await
                .map_err(|error| AccessError::Transport(error.to_string()))?;
            if !response.status().is_success() {
                return Err(AccessError::Rejected {
                    status: response.status().as_u16(),
                });
            }
        }
        Ok(completed)
    }

    /// Upload one complete encrypted attachment and return its object
    /// reference. Access chooses the deployment backend; the caller never
    /// observes HTTP versus S3.
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_attachment_object(
        &self,
        bytes: &[u8],
        host_id: &str,
        device_id: &str,
        session_id: &str,
        channel_id: &str,
        attachment_object_key: &str,
        expires_at_unix_ms: i64,
        identity: &HostIdentity,
    ) -> Result<whalerein_proto::PayloadReference, AccessError> {
        use sha2::Digest as _;
        let mut hasher = sha2::Sha256::new();
        hasher.update(bytes);
        let sha256 = hasher.finalize().to_vec();
        // Access owns the retention check. Keeping the requested expiry lets its
        // typed rejection surface instead of storing an object that expires
        // before the metadata and cache row that name it.
        let expires_at = expires_at_unix_ms;
        let signature_message = |signed_at: i64| {
            format!(
                "whalerein/v1/host-auth|relay|reserve|6|{host_id}|{device_id}|{session_id}|{channel_id}|{ATTACHMENT_OBJECT_PURPOSE}|{attachment_object_key}|{}|{}|{expires_at}|{signed_at}",
                bytes.len(),
                hex::encode(&sha256)
            )
        };
        let intents = Self::part_intents(bytes);
        let reserve = |signed_at: i64, intents: &[serde_json::Value]| {
            serde_json::json!({
                "relayVersion": 6,
                "hostId": host_id,
                "deviceId": device_id,
                "sessionId": session_id,
                "channelId": channel_id,
                "purpose": ATTACHMENT_OBJECT_PURPOSE,
                // `partId` is the legacy wire field name for the object key.
                "partId": attachment_object_key,
                "attachmentScope": session_id,
                "ciphertextBytes": bytes.len(),
                "sha256": STANDARD.encode(&sha256),
                "expiresAtUnixMs": expires_at,
                "signedAtUnixMs": signed_at,
                "signature": URL_SAFE_NO_PAD.encode(
                    identity.sign_authorization(signature_message(signed_at).as_bytes())
                ),
                "partIntents": intents,
            })
        };
        let reserve_at = crate::util::now_unix_ms();
        let mut response = self
            .http
            .post(format!("{}/v1/relay/objects", self.base_url))
            .header("content-type", "application/json")
            .header("WhaleRein-Attachment-Scope", session_id)
            .json(&reserve(reserve_at, &intents))
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            // access-http rejects the S3-only manifest; retry once without it.
            response = self
                .http
                .post(format!("{}/v1/relay/objects", self.base_url))
                .header("content-type", "application/json")
                .header("WhaleRein-Attachment-Scope", session_id)
                .json(&reserve(reserve_at, &[]))
                .send()
                .await
                .map_err(|error| AccessError::Transport(error.to_string()))?;
        }
        if !response.status().is_success() {
            return Err(AccessError::Rejected {
                status: response.status().as_u16(),
            });
        }
        let reservation: serde_json::Value = response
            .json()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        let object_id = reservation
            .get("objectId")
            .and_then(serde_json::Value::as_str)
            .ok_or(AccessError::InvalidBody)?;
        let owner_node_id = reservation
            .get("ownerNodeId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let completed = self
            .upload_reserved_bytes(&reservation, object_id, bytes, &sha256, identity)
            .await?;
        let finish_signed_at = crate::util::now_unix_ms();
        let finish_message = format!(
            "whalerein/v1/host-auth|relay|finish|6|{object_id}|{}|{}|{finish_signed_at}",
            bytes.len(),
            hex::encode(&sha256)
        );
        let finish_signature =
            URL_SAFE_NO_PAD.encode(identity.sign_authorization(finish_message.as_bytes()));
        let response = self
            .http
            .post(format!(
                "{}/v1/relay/objects/{object_id}/finish",
                self.base_url
            ))
            .header("content-type", "application/json")
            .json(&serde_json::json!({
                "relayVersion": 6,
                "ciphertextBytes": bytes.len(),
                "sha256": STANDARD.encode(&sha256),
                "completedParts": completed,
                "signedAtUnixMs": finish_signed_at,
                "signature": finish_signature,
            }))
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            return Err(AccessError::Rejected {
                status: response.status().as_u16(),
            });
        }
        Ok(whalerein_proto::PayloadReference {
            object_id: object_id.to_string(),
            owner_node_id,
            ciphertext_bytes: bytes.len() as u64,
            sha256,
            expires_at_unix_ms: expires_at,
            purpose: whalerein_proto::PayloadPurpose::AttachmentPart as i32,
        })
    }

    /// Upload one result body and return its payload reference. Access chooses
    /// the deployment backend; the caller never observes HTTP versus S3.
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_result_object(
        &self,
        bytes: &[u8],
        host_id: &str,
        device_id: &str,
        session_id: &str,
        channel_id: &str,
        request_id: &str,
        expires_at_unix_ms: i64,
        enrollment_generation: u64,
        connection_ref: &str,
        identity: &HostIdentity,
    ) -> Result<whalerein_proto::PayloadReference, AccessError> {
        use sha2::Digest as _;
        let mut hasher = sha2::Sha256::new();
        hasher.update(bytes);
        let sha256 = hasher.finalize().to_vec();
        let reserve_at = crate::util::now_unix_ms();
        let expires_at = expires_at_unix_ms.min(reserve_at + 300_000);
        let intents = Self::part_intents(bytes);
        let reserve = |signed_at: i64, intents: &[serde_json::Value]| {
            let message = format!(
                "whalerein/v1/host-auth|relay|reserve|6|{host_id}|{device_id}|{session_id}|{channel_id}|PAYLOAD_PURPOSE_RESULT||{}|{}|{expires_at}|{signed_at}",
                bytes.len(),
                hex::encode(&sha256)
            );
            let signature = URL_SAFE_NO_PAD.encode(identity.sign_authorization(message.as_bytes()));
            serde_json::json!({
                "relayVersion": 6,
                "hostId": host_id,
                "deviceId": device_id,
                "sessionId": session_id,
                "channelId": channel_id,
                "purpose": "PAYLOAD_PURPOSE_RESULT",
                "ciphertextBytes": bytes.len(),
                "sha256": STANDARD.encode(&sha256),
                "expiresAtUnixMs": expires_at,
                "signedAtUnixMs": signed_at,
                "signature": signature,
                "requestId": request_id,
                "enrollmentGeneration": enrollment_generation,
                "connectionRef": connection_ref,
                "partIntents": intents,
            })
        };
        let mut response = self
            .http
            .post(format!("{}/v1/relay/objects", self.base_url))
            .header("content-type", "application/json")
            .json(&reserve(reserve_at, &intents))
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if !intents.is_empty()
            && matches!(
                response.status(),
                reqwest::StatusCode::CONFLICT | reqwest::StatusCode::BAD_REQUEST
            )
        {
            // access-http rejects the S3-only manifest; retry once without it.
            response = self
                .http
                .post(format!("{}/v1/relay/objects", self.base_url))
                .header("content-type", "application/json")
                .json(&reserve(reserve_at, &[]))
                .send()
                .await
                .map_err(|error| AccessError::Transport(error.to_string()))?;
        }
        if !response.status().is_success() {
            return Err(AccessError::Rejected {
                status: response.status().as_u16(),
            });
        }
        let reservation: serde_json::Value = response
            .json()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        let object_id = reservation
            .get("objectId")
            .and_then(serde_json::Value::as_str)
            .ok_or(AccessError::InvalidBody)?;
        let owner_node_id = reservation
            .get("ownerNodeId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let completed = self
            .upload_reserved_bytes(&reservation, object_id, bytes, &sha256, identity)
            .await?;
        let finish_signed_at = crate::util::now_unix_ms();
        let finish_message = format!(
            "whalerein/v1/host-auth|relay|finish|6|{object_id}|{}|{}|{finish_signed_at}",
            bytes.len(),
            hex::encode(&sha256)
        );
        let finish_signature =
            URL_SAFE_NO_PAD.encode(identity.sign_authorization(finish_message.as_bytes()));
        let response = self
            .http
            .post(format!(
                "{}/v1/relay/objects/{object_id}/finish",
                self.base_url
            ))
            .header("content-type", "application/json")
            .json(&serde_json::json!({
                "relayVersion": 6,
                "ciphertextBytes": bytes.len(),
                "sha256": STANDARD.encode(&sha256),
                "completedParts": completed,
                "signedAtUnixMs": finish_signed_at,
                "signature": finish_signature,
            }))
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            return Err(AccessError::Rejected {
                status: response.status().as_u16(),
            });
        }
        Ok(whalerein_proto::PayloadReference {
            object_id: object_id.to_string(),
            owner_node_id,
            ciphertext_bytes: bytes.len() as u64,
            sha256,
            expires_at_unix_ms: expires_at,
            purpose: whalerein_proto::PayloadPurpose::Result as i32,
        })
    }

    /// Verify that one referenced ciphertext object still exists at Access.
    ///
    /// The route is provider-backed: Access answers `204` only when the stored
    /// object is present with the reserved length, and `404` when it is gone.
    /// No download plan or provider URL is ever returned.
    pub async fn verify_attachment_object(
        &self,
        object_id: &str,
        host_id: &str,
        device_id: &str,
        trace_id: &str,
        identity: &HostIdentity,
    ) -> Result<VerifyOutcome, AccessError> {
        let signed_at = crate::util::now_unix_ms();
        let message = format!("whalerein/v1/host-auth|relay|object|6|{object_id}|{signed_at}");
        let signature = URL_SAFE_NO_PAD.encode(identity.sign_authorization(message.as_bytes()));
        let mut request = self
            .http
            .post(format!(
                "{}/v1/relay/objects/{object_id}/verify",
                self.base_url
            ))
            .header("WhaleRein-Relay-Epoch", "6")
            .header("WhaleRein-Host-Signed-At-Unix-Ms", signed_at.to_string())
            .header("WhaleRein-Host-Signature", signature)
            // A2: Access authenticates the Host before the row lookup so an
            // authenticated missing row answers 404 instead of an
            // anti-enumeration 401.
            .header("WhaleRein-Host-Id", host_id)
            // Access binds the reservation to one device. The Host passes the
            // open's device so a mis-scoped cache hit is rejected here instead
            // of handing the client an object it may not read.
            .header("WhaleRein-Device-Id", device_id);
        if !trace_id.is_empty() {
            request = request.header("x-whalerein-trace-id", trace_id);
        }
        let response = request
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        let status = response.status();
        if status.is_success() {
            return Ok(VerifyOutcome::Found);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(VerifyOutcome::Missing);
        }
        if status == reqwest::StatusCode::CONFLICT {
            // A3: the provider object exists but its content digest or
            // metadata no longer matches the reservation. Treat it as dead so
            // the Host re-materializes instead of serving corrupt bytes.
            return Ok(VerifyOutcome::Mismatch);
        }
        Err(AccessError::Rejected {
            status: status.as_u16(),
        })
    }

    /// Fence every attachment object reserved for one conversation scope.
    ///
    /// Access rejects fetches for objects reserved before the fence while
    /// objects reserved afterwards stay readable. The call is best effort at
    /// the Host; a 404 means the deployed Access predates the fence route.
    pub async fn fence_attachment_scope(
        &self,
        host_id: &str,
        scope: &str,
        identity: &HostIdentity,
    ) -> Result<(), AccessError> {
        let signed_at = crate::util::now_unix_ms();
        let message = format!("whalerein/v1/host-auth|relay|fence|{host_id}|{scope}|{signed_at}");
        let signature = URL_SAFE_NO_PAD.encode(identity.sign_authorization(message.as_bytes()));
        let response = self
            .http
            .post(format!("{}/v1/relay/attachments/fence", self.base_url))
            .header("content-type", "application/json")
            .header("WhaleRein-Relay-Epoch", "6")
            .header("WhaleRein-Host-Id", host_id)
            .json(&serde_json::json!({
                "host_id": host_id,
                "scope": scope,
                "signed_at_unix_ms": signed_at,
                "signature": signature,
            }))
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if response.status().is_success() || response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(AccessError::Rejected {
            status: response.status().as_u16(),
        })
    }

    /// Delete one referenced ciphertext object as the Host authority.
    ///
    /// The self-heal path calls this after verify reports 404 or 409 so the old
    /// reservation no longer occupies quota or a ready row. Delete is
    /// idempotent: an already missing object answers 404 and is treated as
    /// success.
    pub async fn delete_attachment_object(
        &self,
        object_id: &str,
        host_id: &str,
        device_id: &str,
        trace_id: &str,
        identity: &HostIdentity,
    ) -> Result<(), AccessError> {
        let signed_at = crate::util::now_unix_ms();
        let message = format!("whalerein/v1/host-auth|relay|object|6|{object_id}|{signed_at}");
        let signature = URL_SAFE_NO_PAD.encode(identity.sign_authorization(message.as_bytes()));
        let mut request = self
            .http
            .delete(format!("{}/v1/relay/objects/{object_id}", self.base_url))
            .header("WhaleRein-Relay-Epoch", "6")
            .header("WhaleRein-Host-Signed-At-Unix-Ms", signed_at.to_string())
            .header("WhaleRein-Host-Signature", signature)
            .header("WhaleRein-Host-Id", host_id)
            .header("WhaleRein-Device-Id", device_id);
        if !trace_id.is_empty() {
            request = request.header("x-whalerein-trace-id", trace_id);
        }
        let response = request
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if response.status().is_success() || response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(AccessError::Rejected {
            status: response.status().as_u16(),
        })
    }

    /// Fetch one reserved ciphertext object as the Host authority.
    pub async fn fetch_relay_object(
        &self,
        object_id: &str,
        identity: &HostIdentity,
    ) -> Result<Vec<u8>, AccessError> {
        let signed_at = crate::util::now_unix_ms();
        let message = format!("whalerein/v1/host-auth|relay|object|6|{object_id}|{signed_at}");
        let signature = URL_SAFE_NO_PAD.encode(identity.sign_authorization(message.as_bytes()));
        let response = self
            .http
            .get(format!("{}/v1/relay/objects/{object_id}", self.base_url))
            .header("WhaleRein-Relay-Epoch", "6")
            .header("WhaleRein-Host-Signed-At-Unix-Ms", signed_at.to_string())
            .header("WhaleRein-Host-Signature", signature)
            .send()
            .await
            .map_err(|error| AccessError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            return Err(AccessError::Rejected {
                status: response.status().as_u16(),
            });
        }
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|error| AccessError::Transport(error.to_string()))
    }
}

fn invitation_from_json(value: &serde_json::Value) -> Result<Invitation, AccessError> {
    let field = |camel: &str, snake: &str| {
        value
            .get(camel)
            .or_else(|| value.get(snake))
            .and_then(serde_json::Value::as_str)
    };
    let token = field("token", "token")
        .filter(|token| !token.is_empty())
        .ok_or(AccessError::InvalidBody)?;
    let host_id = field("hostId", "host_id").ok_or(AccessError::InvalidBody)?;
    let pairing_uri = field("pairingUri", "pairing_uri").ok_or(AccessError::InvalidBody)?;
    let expires_at_unix_ms = value
        .get("expiresAtUnixMs")
        .or_else(|| value.get("expires_at_unix_ms"))
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .ok_or(AccessError::InvalidBody)?;
    Ok(Invitation {
        token: token.to_string(),
        host_id: host_id.to_string(),
        expires_at_unix_ms,
        pairing_uri: pairing_uri.to_string(),
    })
}

#[cfg(test)]
mod tests;
