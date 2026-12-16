//! Access object reservation, S3 parts and bounded ciphertext reads.

use md5::{Digest as _, Md5};
use sha2::Sha256;
use whalerein_proto::{
    PayloadReference, RelayObject, RelayObjectDeleteResult, RelayObjectDownloadPlan,
    RelayObjectFinishRequest, RelayObjectHeader, RelayObjectPartGrant, RelayObjectPartIntent,
    RelayObjectPartResult, RelayObjectReservation, RelayObjectReserveRequest,
};

use crate::api::CoreResult;

use super::*;

/// One direct-upload part for an `s3` deployment. Access freezes the manifest
/// at reservation time, so the value is part of the wire contract and cannot
/// be tuned per request.
pub(super) const RELAY_OBJECT_PART_BYTES: usize = 8 * 1024 * 1024;
const MAX_RELAY_OBJECT_PARTS: usize = 10_000;
/// A download plan is a handful of small fields; this bound stops a hostile or
/// broken node from turning the JSON branch into an unbounded allocation.
const MAX_DOWNLOAD_PLAN_BYTES: usize = 64 * 1024;
const MAX_PLAN_URL_BYTES: usize = 8 * 1024;
const MAX_PLAN_HEADERS: usize = 32;
const MAX_SIGNED_HEADER_VALUE_BYTES: usize = 8 * 1024;

impl AccessClient {
    /// Reserve the exact bytes and scope, upload them through the deployment
    /// selected by Access, and publish the object. A returned object is ready
    /// to reference; any failure leaves no referenced object behind.
    ///
    /// Part declarations are S3-only, but the client may not know the
    /// deployment before it reserves. It therefore probes with the ordered
    /// part intents first and, only when Access reports that this deployment
    /// rejects parts, retries the same reservation once without them. Access
    /// stays authoritative: the retry is mode negotiation with one node, not
    /// a fallback to a different backend.
    pub async fn publish_relay_object(
        &self,
        request: &RelayObjectReserveRequest,
        body: &[u8],
    ) -> Result<RelayObject, AccessError> {
        if body.is_empty()
            || body.len() as u64 != request.ciphertext_bytes
            || request.sha256.len() != 32
            || crate::util::sha256(body).as_slice() != request.sha256.as_slice()
        {
            return Err(AccessError::protocol(
                "ciphertext does not match the reservation",
            ));
        }
        let part_intents = relay_object_part_intents(body)?;
        let mut reserve = request.clone();
        reserve.part_intents = part_intents.clone();

        let reservation = self.reserve_relay_object(&reserve).await?;
        // Deleting an object is idempotent. Every failure and every dropped
        // (cancelled) future releases through this guard, so an abandoned
        // reservation cannot stay charged until Access expiry.
        let mut abort = RelayObjectAbort::new(self, &reservation.object_id);
        let completed_parts = if reservation.upload_parts.is_empty() {
            self.upload_relay_object(&reservation, body).await?;
            Vec::new()
        } else {
            self.upload_relay_object_parts(&reservation, &part_intents, body)
                .await?
        };
        let finish = RelayObjectFinishRequest {
            relay_version: request.relay_version,
            ciphertext_bytes: request.ciphertext_bytes,
            sha256: request.sha256.clone(),
            signed_at_unix_ms: request.signed_at_unix_ms,
            signature: request.signature.clone(),
            completed_parts,
        };
        let object = self
            .finish_relay_object(&reservation.object_id, &finish)
            .await?;
        if object.ciphertext_bytes != request.ciphertext_bytes
            || object.sha256.as_slice() != request.sha256.as_slice()
        {
            return Err(AccessError::protocol(
                "published relay object does not match the reservation",
            ));
        }
        abort.disarm();
        Ok(object)
    }

    /// One reservation attempt under the current epoch. The result shape must
    /// describe exactly one physical backend: an HTTP upload path or a full
    /// ordered part manifest.
    async fn reserve_relay_object(
        &self,
        request: &RelayObjectReserveRequest,
    ) -> Result<RelayObjectReservation, AccessError> {
        let url = self.endpoint(&["v1", "relay", "objects"])?;
        let result = self
            .send(
                self.request(reqwest::Method::POST, url, None)
                    .header(RELAY_EPOCH_HEADER, RELAY_EPOCH_V6.to_string())
                    .json(request),
            )
            .await;
        // A deployment that rejects part declarations is the only reason to
        // retry the same reservation, and it is retried exactly once.
        let result = match result {
            Err(error)
                if !request.part_intents.is_empty() && indicates_http_only_deployment(&error) =>
            {
                let mut probe = request.clone();
                probe.part_intents.clear();
                let url = self.endpoint(&["v1", "relay", "objects"])?;
                self.send(
                    self.request(reqwest::Method::POST, url, None)
                        .header(RELAY_EPOCH_HEADER, RELAY_EPOCH_V6.to_string())
                        .json(&probe),
                )
                .await
            }
            other => other,
        };
        let reservation: RelayObjectReservation = result?;
        validate_relay_object_reservation(&reservation)?;
        Ok(reservation)
    }

    /// Upload exactly the reserved ciphertext length through the owning Access
    /// node. The body is never buffered, inspected or re-encoded by Access.
    async fn upload_relay_object(
        &self,
        reservation: &RelayObjectReservation,
        bytes: &[u8],
    ) -> Result<(), AccessError> {
        if bytes.is_empty() || bytes.len() as u64 > reservation.max_bytes {
            return Err(AccessError::protocol(
                "ciphertext does not match the reserved length",
            ));
        }
        let url = self.object_url(&reservation.upload_path)?;
        let mut request = self
            .http
            .put(url)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(RELAY_EPOCH_HEADER, RELAY_EPOCH_V6.to_string())
            .header(reqwest::header::CONTENT_LENGTH, bytes.len().to_string())
            .header(TRACE_HEADER, self.trace_id())
            .timeout(self.transfer_timeout());
        // The directory authenticates the Device bearer on every route. A
        // signed provider URL never receives this credential.
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request
            .body(bytes.to_vec())
            .send()
            .await
            .map_err(|_| AccessError::transport("relay ciphertext upload failed"))?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(parse_error_response(response, MAX_ERROR_BODY_BYTES).await)
    }

    /// Upload every declared part directly to its short-lived signed URL. The
    /// headers Access returns are applied verbatim (including `Content-MD5`),
    /// the provider ETag is collected, and no WhaleRein credential leaves the
    /// Access origin. Parts are sent sequentially in manifest order so the
    /// completed list is already ascending.
    async fn upload_relay_object_parts(
        &self,
        reservation: &RelayObjectReservation,
        intents: &[RelayObjectPartIntent],
        body: &[u8],
    ) -> Result<Vec<RelayObjectPartResult>, AccessError> {
        if reservation.upload_parts.len() != intents.len() {
            return Err(AccessError::protocol(
                "relay object part manifest does not match the reservation",
            ));
        }
        let mut completed = Vec::with_capacity(intents.len());
        let mut offset = 0usize;
        for (intent, grant) in intents.iter().zip(&reservation.upload_parts) {
            if grant.part_number != intent.part_number
                || grant.part_bytes != intent.part_bytes
                || grant.md5.as_slice() != intent.md5.as_slice()
            {
                return Err(AccessError::protocol(
                    "relay object part grant does not match the manifest",
                ));
            }
            let start = offset;
            let end = start
                .checked_add(usize::try_from(intent.part_bytes).unwrap_or(usize::MAX))
                .ok_or_else(|| AccessError::protocol("relay object part is too large"))?;
            let part = body
                .get(start..end)
                .ok_or_else(|| AccessError::protocol("relay object part is out of bounds"))?;
            offset = end;
            self.part_deadline(grant.expires_at_unix_ms)?;
            let url = signed_url(&grant.url)?;
            let mut request = self
                .provider_http
                .put(url)
                .header(reqwest::header::CONTENT_LENGTH, part.len().to_string())
                .timeout(self.part_timeout(grant.expires_at_unix_ms));
            for header in &grant.headers {
                request = apply_signed_header(request, header, Some(part.len() as u64))?;
            }
            let response = request
                .body(bytes::Bytes::copy_from_slice(part))
                .send()
                .await
                .map_err(|_| AccessError::transport("relay object part upload failed"))?;
            if !response.status().is_success() {
                return Err(parse_error_response(response, MAX_ERROR_BODY_BYTES).await);
            }
            let etag = response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| {
                    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
                })
                .ok_or_else(|| AccessError::protocol("relay object part has no ETag"))?;
            completed.push(RelayObjectPartResult {
                part_number: intent.part_number,
                etag: etag.to_owned(),
                part_bytes: intent.part_bytes,
            });
        }
        if offset != body.len() {
            return Err(AccessError::protocol(
                "relay object part manifest does not cover the ciphertext",
            ));
        }
        Ok(completed)
    }

    /// Publish the reserved object only after the upload validated. Until this
    /// call succeeds, no reference may be submitted or published.
    async fn finish_relay_object(
        &self,
        object_id: &str,
        finish: &RelayObjectFinishRequest,
    ) -> Result<RelayObject, AccessError> {
        let url = self.endpoint(&["v1", "relay", "objects", object_id, "finish"])?;
        let object: RelayObject = self
            .send(
                self.request(reqwest::Method::POST, url, None)
                    .header(RELAY_EPOCH_HEADER, RELAY_EPOCH_V6.to_string())
                    .json(finish),
            )
            .await?;
        if object.object_id != object_id {
            return Err(AccessError::protocol("relay object identity mismatch"));
        }
        Ok(object)
    }

    /// Fetch one complete referenced ciphertext through the single authorized
    /// object-read route. The owning Access node either streams the ciphertext
    /// (`application/octet-stream`) or returns a short-lived direct download
    /// plan (`application/json`). Both paths end in exact length, SHA-256 and
    /// AEAD verification, and neither retries through another backend.
    pub async fn fetch_relay_object(
        &self,
        reference: &PayloadReference,
    ) -> Result<Vec<u8>, AccessError> {
        // The buffered and streaming variants read the same short-lived
        // capability. Enforce its shape and deadline before either path can
        // contact Access, so an expired reference is a terminal error rather
        // than an HTTP failure or (if the node still serves it) a usable read.
        validate_stream_reference(reference)?;
        let request = self.relay_object_request(reference, self.transfer_timeout())?;
        let response = request
            .send()
            .await
            .map_err(|_| AccessError::transport("relay ciphertext fetch failed"))?;
        if !response.status().is_success() {
            return Err(parse_error_response(response, MAX_ERROR_BODY_BYTES).await);
        }
        match response_content_type(&response) {
            Some(RelayObjectResponseType::Json) => {
                let bytes = read_bounded(response, MAX_DOWNLOAD_PLAN_BYTES).await?;
                let plan: RelayObjectDownloadPlan = crate::api::decode_json(&bytes)?;
                self.fetch_relay_object_plan(reference, plan).await
            }
            Some(RelayObjectResponseType::Stream) => {
                let limit = usize::try_from(reference.ciphertext_bytes)
                    .map_err(|_| AccessError::protocol("relay object length is too large"))?;
                let bytes = read_bounded(response, limit).await?;
                verify_reference_bytes(reference, &bytes)?;
                Ok(bytes)
            }
            None => Err(AccessError::protocol(
                "unexpected relay object response representation",
            )),
        }
    }

    /// Stream one referenced ciphertext into `sink` without buffering it.
    ///
    /// The owning Access node chooses between a raw `application/octet-stream`
    /// response and a short-lived signed download plan. Both representations
    /// run through the same incremental checks: the reference must not be
    /// expired, every received byte is counted and hashed, the stream must end
    /// at exactly `ciphertext_bytes`, and the completed SHA-256 must match the
    /// reference. A sink failure aborts the transfer and is returned verbatim.
    pub async fn stream_relay_object<F>(
        &self,
        reference: &PayloadReference,
        sink: F,
    ) -> Result<(), RelayObjectStreamError>
    where
        F: FnMut(&[u8]) -> CoreResult<()>,
    {
        validate_stream_reference(reference)?;
        let request = self.relay_object_request(reference, self.reference_timeout(reference))?;
        let response = request
            .send()
            .await
            .map_err(|_| AccessError::transport("relay ciphertext fetch failed"))?;
        if !response.status().is_success() {
            return Err(parse_error_response(response, MAX_ERROR_BODY_BYTES)
                .await
                .into());
        }
        match response_content_type(&response) {
            Some(RelayObjectResponseType::Json) => {
                let bytes = read_bounded(response, MAX_DOWNLOAD_PLAN_BYTES).await?;
                let plan: RelayObjectDownloadPlan = crate::api::decode_json(&bytes)?;
                self.stream_relay_object_plan(reference, plan, sink).await
            }
            Some(RelayObjectResponseType::Stream) => {
                consume_relay_object_stream(response, reference, sink).await
            }
            None => {
                Err(AccessError::protocol("unexpected relay object response representation").into())
            }
        }
    }

    /// Retrieve the direct download plan, validate it against the reference,
    /// then stream the signed URL with exactly the headers the plan lists. The
    /// provider never receives the WhaleRein bearer.
    async fn stream_relay_object_plan<F>(
        &self,
        reference: &PayloadReference,
        plan: RelayObjectDownloadPlan,
        sink: F,
    ) -> Result<(), RelayObjectStreamError>
    where
        F: FnMut(&[u8]) -> CoreResult<()>,
    {
        let request = self.relay_object_plan_request(reference, &plan)?;
        let response = request
            .send()
            .await
            .map_err(|_| AccessError::transport("relay object download failed"))?;
        if !response.status().is_success() {
            return Err(parse_error_response(response, MAX_ERROR_BODY_BYTES)
                .await
                .into());
        }
        consume_relay_object_stream(response, reference, sink).await
    }

    /// Build the authorized single-object read request. The directory rechecks
    /// the authenticated Device principal on every ciphertext release, just
    /// like every other request route.
    fn relay_object_request(
        &self,
        reference: &PayloadReference,
        timeout: Duration,
    ) -> Result<reqwest::RequestBuilder, AccessError> {
        let url = self.endpoint(&["v1", "relay", "objects", &reference.object_id])?;
        let mut request = self
            .http
            .get(url)
            .header(RELAY_EPOCH_HEADER, RELAY_EPOCH_V6.to_string())
            .header(
                reqwest::header::ACCEPT,
                "application/octet-stream, application/json",
            )
            .header(TRACE_HEADER, self.trace_id())
            .timeout(timeout);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        Ok(request)
    }

    /// Validate a direct download plan and build the signed provider request.
    fn relay_object_plan_request(
        &self,
        reference: &PayloadReference,
        plan: &RelayObjectDownloadPlan,
    ) -> Result<reqwest::RequestBuilder, AccessError> {
        validate_download_plan(reference, plan)?;
        let url = signed_url(&plan.url)?;
        let mut request = self
            .provider_http
            .get(url)
            .timeout(self.plan_timeout(plan.expires_at_unix_ms));
        for header in &plan.headers {
            request = apply_signed_header(request, header, None)?;
        }
        Ok(request)
    }

    /// Read a direct download plan, verify it against the reference, then GET
    /// the signed URL with exactly the headers the plan lists. The provider
    /// never receives the WhaleRein bearer.
    async fn fetch_relay_object_plan(
        &self,
        reference: &PayloadReference,
        plan: RelayObjectDownloadPlan,
    ) -> Result<Vec<u8>, AccessError> {
        let request = self.relay_object_plan_request(reference, &plan)?;
        let response = request
            .send()
            .await
            .map_err(|_| AccessError::transport("relay object download failed"))?;
        if !response.status().is_success() {
            return Err(parse_error_response(response, MAX_ERROR_BODY_BYTES).await);
        }
        if response
            .content_length()
            .is_some_and(|length| length != reference.ciphertext_bytes)
        {
            return Err(AccessError::protocol(
                "relay object download length does not match the reference",
            ));
        }
        let limit = usize::try_from(reference.ciphertext_bytes)
            .map_err(|_| AccessError::protocol("relay object length is too large"))?;
        let bytes = read_bounded(response, limit).await?;
        verify_reference_bytes(reference, &bytes)?;
        Ok(bytes)
    }

    /// Bound one signed request by both the transfer budget and the grant
    /// deadline, so an expired plan can never keep a bulk transfer alive.
    fn plan_timeout(&self, expires_at_unix_ms: i64) -> Duration {
        let remaining = expires_at_unix_ms.saturating_sub(now_unix_ms());
        let remaining = Duration::from_millis(u64::try_from(remaining).unwrap_or(0));
        self.transfer_timeout().min(remaining)
    }

    /// A reference is a short-lived capability. A plain HTTP stream is bounded
    /// by the same deadline as a signed plan so it cannot outlive its grant.
    fn reference_timeout(&self, reference: &PayloadReference) -> Duration {
        self.plan_timeout(reference.expires_at_unix_ms)
    }

    fn part_timeout(&self, expires_at_unix_ms: i64) -> Duration {
        self.plan_timeout(expires_at_unix_ms)
    }

    fn part_deadline(&self, expires_at_unix_ms: i64) -> Result<(), AccessError> {
        if expires_at_unix_ms <= now_unix_ms() {
            return Err(AccessError::protocol("relay object part grant has expired"));
        }
        Ok(())
    }

    /// Bounded, idempotent release of a reserved or ready object. Best effort:
    /// a failed delete stays charged until Access expires it.
    pub async fn delete_relay_object(
        &self,
        object_id: &str,
    ) -> Result<RelayObjectDeleteResult, AccessError> {
        let url = self.endpoint(&["v1", "relay", "objects", object_id])?;
        self.send(
            self.request(reqwest::Method::DELETE, url, None)
                .header(RELAY_EPOCH_HEADER, RELAY_EPOCH_V6.to_string()),
        )
        .await
    }

    fn transfer_timeout(&self) -> Duration {
        Duration::from_millis(u64::from(self.transport.transfer_timeout_ms))
    }

    /// Resolve an Access-supplied node-scoped path under the configured Access
    /// origin while preserving a deployment ingress prefix.
    fn object_url(&self, path: &str) -> Result<Url, AccessError> {
        let mut url = self.base.clone();
        let prefix = url.path().trim_end_matches('/').to_owned();
        let relative = path.trim_start_matches('/');
        url.set_path(&format!("{prefix}/{relative}"));
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }
}

enum RelayObjectResponseType {
    Json,
    Stream,
}

fn response_content_type(response: &reqwest::Response) -> Option<RelayObjectResponseType> {
    let value = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)?
        .to_str()
        .ok()?;
    let media_type = value.split(';').next()?.trim().to_ascii_lowercase();
    match media_type.as_str() {
        "application/json" => Some(RelayObjectResponseType::Json),
        "application/octet-stream" => Some(RelayObjectResponseType::Stream),
        _ => None,
    }
}

/// Why one streamed relay-object download stopped.
///
/// Transport, protocol and final digest failures stay in the [`AccessError`]
/// space. A callback failure is returned verbatim so attachment decoding keeps
/// its own frame or plaintext error instead of a generic transport failure.
#[derive(Debug)]
pub enum RelayObjectStreamError {
    Access(AccessError),
    Sink(CoreError),
}

impl From<AccessError> for RelayObjectStreamError {
    fn from(error: AccessError) -> Self {
        Self::Access(error)
    }
}

impl From<CoreError> for RelayObjectStreamError {
    fn from(error: CoreError) -> Self {
        Self::Sink(error)
    }
}

/// A protocol failure that carries a stable wire code, so `AccessError` ->
/// `CoreError` keeps the contract code instead of collapsing to `internal`.
fn protocol_with_code(message: impl Into<String>, code: ErrorCode) -> AccessError {
    AccessError {
        kind: AccessErrorKind::Protocol,
        status: None,
        code: Some(code),
        message: message.into(),
        reason: String::new(),
        meter: None,
        reset_at: None,
        retry_after_ms: None,
    }
}

/// Reject a reference that cannot describe a complete, live relay object.
fn validate_stream_reference(reference: &PayloadReference) -> Result<(), AccessError> {
    if reference.object_id.len() != 32
        || !reference
            .object_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || reference.ciphertext_bytes == 0
        || reference.sha256.len() != 32
    {
        return Err(AccessError::protocol("invalid relay object reference"));
    }
    if reference.expires_at_unix_ms <= 0 || reference.expires_at_unix_ms <= now_unix_ms() {
        return Err(protocol_with_code(
            "relay object reference has expired",
            ErrorCode::Expired,
        ));
    }
    Ok(())
}

/// Deliver one raw ciphertext response to `sink` while checking the reference
/// incrementally. No body bytes are retained by this function.
async fn consume_relay_object_stream<F>(
    mut response: reqwest::Response,
    reference: &PayloadReference,
    mut sink: F,
) -> Result<(), RelayObjectStreamError>
where
    F: FnMut(&[u8]) -> CoreResult<()>,
{
    if response
        .content_length()
        .is_some_and(|length| length != reference.ciphertext_bytes)
    {
        return Err(protocol_with_code(
            "relay object download length does not match the reference",
            ErrorCode::PayloadDigestMismatch,
        )
        .into());
    }
    let mut hasher = Sha256::new();
    let mut received: u64 = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| AccessError::transport("relay object download could not be read"))?
    {
        received = received
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| AccessError::protocol("relay object length is too large"))?;
        if received > reference.ciphertext_bytes {
            return Err(protocol_with_code(
                "relay object length does not match the reference",
                ErrorCode::PayloadDigestMismatch,
            )
            .into());
        }
        hasher.update(&chunk);
        sink(&chunk)?;
    }
    if received != reference.ciphertext_bytes {
        return Err(protocol_with_code(
            "relay object length does not match the reference",
            ErrorCode::PayloadDigestMismatch,
        )
        .into());
    }
    if hasher.finalize().as_slice() != reference.sha256.as_slice() {
        return Err(protocol_with_code(
            "relay object digest does not match the reference",
            ErrorCode::PayloadDigestMismatch,
        )
        .into());
    }
    Ok(())
}

/// Split the complete ciphertext into the ordered part manifest an `s3`
/// deployment requires. The final part is the remainder; the lengths are exact
/// and cover the whole object. MD5 is only a provider-side transport checksum:
/// the whole-object SHA-256 remains the integrity authority.
fn relay_object_part_intents(body: &[u8]) -> Result<Vec<RelayObjectPartIntent>, AccessError> {
    if body.is_empty() {
        return Err(AccessError::protocol("relay object ciphertext is empty"));
    }
    let count = body.len().div_ceil(RELAY_OBJECT_PART_BYTES);
    if count > MAX_RELAY_OBJECT_PARTS {
        return Err(AccessError {
            kind: AccessErrorKind::Protocol,
            status: None,
            code: Some(ErrorCode::PayloadTooLarge),
            message: "relay object exceeds the maximum part count".into(),
            reason: String::new(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        });
    }
    let mut parts = Vec::with_capacity(count);
    for (index, chunk) in body.chunks(RELAY_OBJECT_PART_BYTES).enumerate() {
        let part_number =
            u32::try_from(index + 1).map_err(|_| AccessError::protocol("too many parts"))?;
        parts.push(RelayObjectPartIntent {
            part_number,
            part_bytes: chunk.len() as u64,
            md5: Md5::digest(chunk).to_vec(),
        });
    }
    Ok(parts)
}

/// A reservation must describe exactly one backend. Both carriers together,
/// neither carrier, or a malformed part manifest could let a caller upload to
/// a destination the server did not authorize.
fn validate_relay_object_reservation(
    reservation: &RelayObjectReservation,
) -> Result<(), AccessError> {
    if reservation.object_id.is_empty()
        || reservation.object_id.len() != 32
        || !reservation
            .object_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(AccessError::protocol("invalid relay object reservation"));
    }
    match (
        reservation.upload_path.is_empty(),
        reservation.upload_parts.is_empty(),
    ) {
        (false, true) => Ok(()),
        (true, false) => {
            if reservation.upload_parts.len() > MAX_RELAY_OBJECT_PARTS {
                return Err(AccessError::protocol(
                    "relay object reservation has too many parts",
                ));
            }
            for (index, part) in reservation.upload_parts.iter().enumerate() {
                validate_part_grant(part, index)?;
            }
            Ok(())
        }
        _ => Err(AccessError::protocol(
            "relay object reservation does not select exactly one backend",
        )),
    }
}

fn validate_part_grant(part: &RelayObjectPartGrant, index: usize) -> Result<(), AccessError> {
    let expected = u32::try_from(index + 1)
        .map_err(|_| AccessError::protocol("invalid relay object part grant"))?;
    if part.part_number != expected
        || part.part_bytes == 0
        || part.md5.len() != 16
        || part.expires_at_unix_ms <= 0
        || part.url.is_empty()
        || part.url.len() > MAX_PLAN_URL_BYTES
        || part.headers.len() > MAX_PLAN_HEADERS
    {
        return Err(AccessError::protocol("invalid relay object part grant"));
    }
    Ok(())
}

/// The plan is a capability for the exact object the reference names. A
/// mismatched owner, length or digest is treated as a substituted object and
/// rejected before any provider request.
fn validate_download_plan(
    reference: &PayloadReference,
    plan: &RelayObjectDownloadPlan,
) -> Result<(), AccessError> {
    if plan.owner_node_id.is_empty() || plan.owner_node_id != reference.owner_node_id {
        return Err(AccessError::protocol(
            "relay object download plan owner does not match the reference",
        ));
    }
    if plan.ciphertext_bytes != reference.ciphertext_bytes
        || plan.ciphertext_bytes == 0
        || plan.sha256.len() != 32
        || plan.sha256.as_slice() != reference.sha256.as_slice()
    {
        return Err(AccessError::protocol(
            "relay object download plan does not match the reference",
        ));
    }
    if plan.expires_at_unix_ms <= now_unix_ms() {
        return Err(AccessError::protocol(
            "relay object download plan has expired",
        ));
    }
    if plan.url.is_empty()
        || plan.url.len() > MAX_PLAN_URL_BYTES
        || plan.headers.len() > MAX_PLAN_HEADERS
    {
        return Err(AccessError::protocol("invalid relay object download plan"));
    }
    Ok(())
}

fn verify_reference_bytes(reference: &PayloadReference, bytes: &[u8]) -> Result<(), AccessError> {
    if bytes.len() as u64 != reference.ciphertext_bytes {
        return Err(protocol_with_code(
            "relay object length does not match the reference",
            ErrorCode::PayloadDigestMismatch,
        ));
    }
    if crate::util::sha256(bytes).as_slice() != reference.sha256.as_slice() {
        return Err(protocol_with_code(
            "relay object digest does not match the reference",
            ErrorCode::PayloadDigestMismatch,
        ));
    }
    Ok(())
}

fn signed_url(raw: &str) -> Result<Url, AccessError> {
    let url = Url::parse(raw).map_err(|_| AccessError::protocol("invalid signed object URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(AccessError::protocol("invalid signed object URL"));
    }
    Ok(url)
}

/// Apply one server-supplied header verbatim. Credential-bearing or
/// request-framing names are refused so a plan can never forward the WhaleRein
/// bearer, redirect the connection or smuggle a body length.
///
/// A provider part signature covers `Content-Length`, and Access forwards that
/// signed header. The upload already sets the exact part length, so a listed
/// value is accepted only when it matches and is then skipped instead of being
/// duplicated. A download has no body, so any listed length is refused.
pub(super) fn apply_signed_header(
    builder: reqwest::RequestBuilder,
    header: &RelayObjectHeader,
    body_length: Option<u64>,
) -> Result<reqwest::RequestBuilder, AccessError> {
    let name = header.name.trim().to_ascii_lowercase();
    if name == "content-length" {
        let listed = header.value.trim().parse::<u64>().ok();
        return match (body_length, listed) {
            (Some(expected), Some(listed)) if expected == listed => Ok(builder),
            _ => Err(AccessError::protocol("invalid signed object header")),
        };
    }
    if name.is_empty()
        || header.value.len() > MAX_SIGNED_HEADER_VALUE_BYTES
        || matches!(
            name.as_str(),
            "authorization"
                | "proxy-authorization"
                | "cookie"
                | "host"
                | "transfer-encoding"
                | "connection"
        )
    {
        return Err(AccessError::protocol("invalid signed object header"));
    }
    let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| AccessError::protocol("invalid signed object header"))?;
    let value = reqwest::header::HeaderValue::from_str(&header.value)
        .map_err(|_| AccessError::protocol("invalid signed object header"))?;
    Ok(builder.header(name, value))
}

/// Whether an Access error means "this deployment has no part uploads".
///
/// Access is authoritative and may express the rejection as a 409 backend or
/// contract mismatch, or as a request-level `invalid_argument` when the body
/// fails validation. Any other error is final. Callers retry at most once and
/// only with the same signed reservation, now without parts.
fn indicates_http_only_deployment(error: &AccessError) -> bool {
    match error.status {
        Some(409) => matches!(
            error.reason.as_str(),
            "backend_mismatch" | "contract_mismatch"
        ),
        Some(400) => error.code == Some(ErrorCode::InvalidArgument),
        _ => false,
    }
}

/// Best-effort release for a reservation abandoned by cancellation. A dropped
/// future cannot await the DELETE, so it schedules one bounded request; a
/// normal failure path also relies on the same idempotent release.
struct RelayObjectAbort<'a> {
    client: &'a AccessClient,
    object_id: String,
    armed: bool,
}

impl<'a> RelayObjectAbort<'a> {
    fn new(client: &'a AccessClient, object_id: &str) -> Self {
        Self {
            client,
            object_id: object_id.to_owned(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RelayObjectAbort<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let client = self.client.clone();
        let object_id = std::mem::take(&mut self.object_id);
        // Ciphertext, URLs and object identity are never logged.
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(async move {
                let _ = client.delete_relay_object(&object_id).await;
            });
        }
    }
}
