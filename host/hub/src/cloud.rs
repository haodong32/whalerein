//! Bearer-authenticated Cloud Host enrollment and disable requests.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::http_url::{
    encoded_endpoint, require_no_query_or_fragment, require_root_path, validate_http_endpoint,
    LoopbackHttp,
};
use crate::transport::crypto::HostIdentity;
use crate::util::now_unix_ms;

const HOST_PROOF_HEADER: &str = "X-Whalerein-Host-Proof";
const ENROLLMENT_PREFIX: &str = "whalerein/v1/enrollment";
const AUTHORIZATION_VERSION: &str = "whalerein/v1/ext-auth-v1";
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);
const PROBES_PER_CANDIDATE: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateNode {
    #[serde(rename = "nodeId")]
    pub node_id: String,
    #[serde(rename = "regionId")]
    pub region_id: String,
    #[serde(rename = "httpsUrl")]
    pub https_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeProbe {
    #[serde(rename = "nodeId")]
    pub node_id: String,
    #[serde(rename = "rttMs")]
    pub rtt_ms: u32,
}

#[derive(Debug, Clone)]
pub enum RouteCheckDecision {
    Stay {
        reason: String,
        candidates: Vec<CandidateNode>,
    },
    Switch {
        reason: String,
        credential: Box<RelayCredential>,
        candidates: Vec<CandidateNode>,
    },
}

#[derive(Clone)]
pub struct CloudEnrollmentConfig {
    pub api_origin: String,
    pub host_id: String,
    pub display_name: String,
    pub service: String,
    pub environment: String,
    pub allow_loopback: bool,
    /// Optional PEM root for a private/local Access deployment.
    pub ca_pem: Option<Vec<u8>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RelayCredential {
    pub ws_url: String,
    pub username: String,
    pub password: String,
    pub node_id: String,
    pub incarnation: String,
    pub authority_public_key: String,
    pub access_origin: String,
    /// Cloud control-plane origin that signs managed scoped authorities.
    pub issuer: String,
    pub workspace_id: String,
    pub region: String,
    pub service: String,
    pub environment: String,
    pub enrollment_revision: String,
    pub operation_id: String,
}

impl std::fmt::Debug for RelayCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayCredential")
            .field("username", &self.username)
            .field("region", &self.region)
            .field("operation_id", &self.operation_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentRejection {
    HostQuotaExceeded,
    EnrollmentPaused,
    HostAlreadyBound,
    RemovalPending,
    ReauthenticationRequired,
}

impl EnrollmentRejection {
    fn from_code(code: &str) -> Option<Self> {
        match code {
            "host_quota_exceeded" => Some(Self::HostQuotaExceeded),
            "enrollment_paused" => Some(Self::EnrollmentPaused),
            "host_already_bound" => Some(Self::HostAlreadyBound),
            "removal_pending" => Some(Self::RemovalPending),
            "reauthentication_required" => Some(Self::ReauthenticationRequired),
            _ => None,
        }
    }
}

impl std::fmt::Display for EnrollmentRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::HostQuotaExceeded => "workspace Host quota is exhausted",
            Self::EnrollmentPaused => "new Host enrollment is paused",
            Self::HostAlreadyBound => "Host is already bound to another workspace",
            Self::RemovalPending => "previous Host removal is still pending",
            Self::ReauthenticationRequired => "sign in again before enrolling this Host",
        };
        f.write_str(message)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CloudError {
    #[error("{0}")]
    Invalid(String),
    #[error("Cloud session was refused")]
    Unauthorized,
    #[error("Host enrollment rejected: {0}")]
    EnrollmentRejected(EnrollmentRejection),
    #[error("{0} returned HTTP {1}")]
    Http(&'static str, u16),
    #[error("Cloud Host request failed")]
    Network,
    #[error("Cloud Host disable is pending")]
    DisablePending,
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Rejected(String),
}

pub struct CloudEnrollment {
    http: reqwest::Client,
    config: CloudEnrollmentConfig,
    identity: HostIdentity,
}

impl RelayCredential {
    pub fn authority(&self) -> String {
        format!("cloud:{}:{}", self.workspace_id, self.region)
    }

    /// Decode the pinned Access authority verification key from the enrollment
    /// credential. The credential emits standard base64; older local stacks may
    /// use the URL-safe form.
    pub fn authority_verification_key(&self) -> Option<[u8; 32]> {
        let bytes = STANDARD
            .decode(self.authority_public_key.as_bytes())
            .or_else(|_| URL_SAFE_NO_PAD.decode(self.authority_public_key.as_bytes()))
            .ok()?;
        bytes.try_into().ok()
    }
}

impl CloudEnrollment {
    pub fn new(
        mut config: CloudEnrollmentConfig,
        identity: HostIdentity,
    ) -> Result<Self, CloudError> {
        config.api_origin = config.api_origin.trim_end_matches('/').to_string();
        validate_origin(&config.api_origin, config.allow_loopback)?;
        if !valid_cloud_host_id(&config.host_id) {
            return Err(CloudError::Invalid("Host id is invalid".into()));
        }
        // With reqwest's provider-free native roots, library callers also
        // need the shared AWS-LC provider before constructing a client.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut builder = reqwest::Client::builder()
            .user_agent("whalerein-hub")
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        if let Some(ca) = &config.ca_pem {
            builder = builder.add_root_certificate(
                reqwest::Certificate::from_pem(ca)
                    .map_err(|_| CloudError::Invalid("Cloud CA certificate is invalid".into()))?,
            );
        }
        let http = builder.build().map_err(|_| {
            CloudError::Invalid("Cloud HTTP client configuration is invalid".into())
        })?;
        Ok(Self {
            http,
            config,
            identity,
        })
    }

    pub async fn enroll_with_bearer(
        &self,
        bearer: &str,
        expected_workspace: &str,
    ) -> Result<RelayCredential, CloudError> {
        self.enroll_with_bearer_and_probes(bearer, expected_workspace, &[])
            .await
    }

    pub async fn enroll_with_bearer_and_probes(
        &self,
        bearer: &str,
        expected_workspace: &str,
        probes: &[NodeProbe],
    ) -> Result<RelayCredential, CloudError> {
        let signing_key = self.identity.authorization_public_key();
        let pq_key = self.identity.pq_public_key();
        let subject = format!("{}:{}", self.config.host_id, URL_SAFE_NO_PAD.encode(pq_key));
        let mut body = json!({
            "hostId": self.config.host_id,
            "displayName": self.config.display_name,
            "hostSigningPublicKey": STANDARD.encode(signing_key),
            "hostPqPublicKey": STANDARD.encode(pq_key),
        });
        if !probes.is_empty() {
            body["probes"] = json!(probes);
        }
        let response = self
            .http
            .post(format!(
                "{}/api/hosts/enroll-authorization",
                self.config.api_origin
            ))
            .bearer_auth(bearer)
            .header(
                HOST_PROOF_HEADER,
                self.host_proof("enroll_authorization", &subject),
            )
            .json(&body)
            .send()
            .await
            .map_err(|_| CloudError::Network)?;
        let status = response.status();
        if !status.is_success() {
            let code = response
                .json::<Value>()
                .await
                .ok()
                .and_then(|body| body["code"].as_str().map(str::to_owned));
            return Err(code
                .as_deref()
                .and_then(EnrollmentRejection::from_code)
                .map(CloudError::EnrollmentRejected)
                .unwrap_or_else(|| http_error(status, "Host enrollment authorization", true)));
        }
        let payload: Value = response.json().await.map_err(|_| {
            CloudError::Protocol("Host enrollment authorization response is invalid".into())
        })?;
        self.enroll(&payload, expected_workspace).await
    }

    pub async fn disable_host(&self, bearer: &str) -> Result<(), CloudError> {
        let response = self
            .http
            .post(encoded_endpoint(
                &self.config.api_origin,
                &["api", "hosts", self.config.host_id.as_str(), "disable"],
            ))
            .bearer_auth(bearer)
            .header(
                HOST_PROOF_HEADER,
                self.host_proof("disable", &self.config.host_id),
            )
            .send()
            .await
            .map_err(|_| CloudError::Network)?;
        match response.status() {
            reqwest::StatusCode::NO_CONTENT => Ok(()),
            reqwest::StatusCode::ACCEPTED => Err(CloudError::DisablePending),
            reqwest::StatusCode::UNAUTHORIZED => Err(CloudError::Unauthorized),
            reqwest::StatusCode::FORBIDDEN => {
                Err(CloudError::Rejected("Host disable was refused".into()))
            }
            status => Err(CloudError::Http("Host disable", status.as_u16())),
        }
    }

    /// Fetch the region-stratified candidate Access node list using a Cloud
    /// bearer token (used before initial enrollment).
    pub async fn fetch_candidates_with_bearer(
        &self,
        bearer: &str,
    ) -> Result<Vec<CandidateNode>, CloudError> {
        let response = self
            .http
            .get(format!("{}/api/v1/hub/candidates", self.config.api_origin))
            .bearer_auth(bearer)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| CloudError::Network)?;
        check_response(response.status(), "Hub candidates", true)?;
        parse_candidates_response(response).await
    }

    /// Fetch the region-stratified candidate Access node list using a signed
    /// Host ownership proof (used by already-enrolled Hubs during idle checks).
    pub async fn fetch_candidates_with_proof(&self) -> Result<Vec<CandidateNode>, CloudError> {
        let response = self
            .http
            .get(format!("{}/api/v1/hub/candidates", self.config.api_origin))
            .header(
                HOST_PROOF_HEADER,
                self.host_proof("hub_candidates", &self.config.host_id),
            )
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| CloudError::Network)?;
        check_response(response.status(), "Hub candidates", false)?;
        parse_candidates_response(response).await
    }

    /// Concurrently measure HTTP `/healthz` RTT (min of up to 2 probes, 1.5s
    /// per-probe timeout, 2s total budget) to each candidate Access node.
    /// A candidate that fails its first probe fast-fails immediately so an
    /// unreachable overseas node never stalls login or migration.
    pub async fn probe_candidates(&self, candidates: &[CandidateNode]) -> Vec<NodeProbe> {
        const TOTAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
        let deadline = tokio::time::Instant::now() + TOTAL_BUDGET;
        let (results_tx, mut results_rx) = tokio::sync::mpsc::unbounded_channel::<(String, u32)>();
        let mut set = tokio::task::JoinSet::new();
        for cand in candidates {
            let url = format!("{}/healthz", cand.https_url.trim_end_matches('/'));
            if validate_origin(
                cand.https_url.trim_end_matches('/'),
                self.config.allow_loopback,
            )
            .is_err()
            {
                continue;
            }
            let node_id = cand.node_id.clone();
            let http = self.http.clone();
            let results_tx = results_tx.clone();
            set.spawn(async move {
                for _ in 0..PROBES_PER_CANDIDATE {
                    let started = std::time::Instant::now();
                    let ok = matches!(
                        http.get(&url).timeout(PROBE_TIMEOUT).send().await,
                        Ok(resp) if resp.status().is_success()
                    );
                    if !ok {
                        break;
                    }
                    let elapsed = started.elapsed().as_millis().clamp(1, 60_000) as u32;
                    // Publish each successful probe immediately. A second probe
                    // cut off by the total budget must not discard a first
                    // result that already completed inside it.
                    let _ = results_tx.send((node_id.clone(), elapsed));
                }
            });
        }
        drop(results_tx);
        let mut best: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
        let mut record = |node_id: String, rtt_ms: u32| {
            best.entry(node_id)
                .and_modify(|previous| *previous = (*previous).min(rtt_ms))
                .or_insert(rtt_ms);
        };
        loop {
            tokio::select! {
                biased;
                Some((node_id, rtt_ms)) = results_rx.recv() => record(node_id, rtt_ms),
                joined = set.join_next() => {
                    if joined.is_some() {
                        continue;
                    }
                    while let Ok((node_id, rtt_ms)) = results_rx.try_recv() {
                        record(node_id, rtt_ms);
                    }
                    break;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    set.abort_all();
                    break;
                }
            }
        }
        let _ = record;
        best.into_iter()
            .map(|(node_id, rtt_ms)| NodeProbe { node_id, rtt_ms })
            .collect()
    }

    /// Ask Central whether this idle Hub should stay on its current Access node
    /// or migrate to a better one. When Central returns `switch`, this method
    /// enrolls on the target Access node and returns the fresh `RelayCredential`.
    pub async fn check_route(
        &self,
        current_access_origin: &str,
        expected_workspace: &str,
        connected_clients: usize,
        recent_disconnects: usize,
        probes: &[NodeProbe],
    ) -> Result<RouteCheckDecision, CloudError> {
        let response = self
            .http
            .post(format!("{}/api/v1/hub/route-check", self.config.api_origin))
            .header(
                HOST_PROOF_HEADER,
                self.host_proof("route_check", &self.config.host_id),
            )
            .json(&json!({
                "hostId": self.config.host_id,
                "currentAccessOrigin": current_access_origin,
                "connectedClients": connected_clients,
                "recentDisconnects": recent_disconnects,
                "probes": probes,
            }))
            .send()
            .await
            .map_err(|_| CloudError::Network)?;
        check_response(response.status(), "Hub route check", false)?;
        let payload: Value = response
            .json()
            .await
            .map_err(|_| CloudError::Protocol("Hub route check response is invalid".into()))?;
        let candidates: Vec<CandidateNode> = payload
            .get("candidates")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let reason = payload["reason"].as_str().unwrap_or_default().to_string();
        match payload["action"].as_str() {
            Some("switch") => {
                let enroll_payload = json!({
                    "authorization": payload["authorization"],
                    "route": payload["target"],
                });
                let credential = self.enroll(&enroll_payload, expected_workspace).await?;
                Ok(RouteCheckDecision::Switch {
                    reason,
                    credential: Box::new(credential),
                    candidates,
                })
            }
            Some("stay") => Ok(RouteCheckDecision::Stay { reason, candidates }),
            _ => Err(CloudError::Protocol(
                "Hub route check returned unknown action".into(),
            )),
        }
    }

    fn host_proof(&self, purpose: &str, subject: &str) -> String {
        let issued_at = now_unix_ms();
        let mut nonce = [0u8; 16];
        crate::util::fill_random(&mut nonce);
        let nonce = URL_SAFE_NO_PAD.encode(nonce);
        let text = format!(
            "whalerein/v1/host-proof-v1\n|{purpose}\n|{}\n|{subject}\n|{issued_at}\n|{nonce}",
            self.config.host_id
        );
        let signature = URL_SAFE_NO_PAD.encode(self.identity.sign_external_proof(text.as_bytes()));
        let proof = json!({
            "hostId": self.config.host_id,
            "issuedAt": issued_at,
            "nonce": nonce,
            "signature": signature,
        });
        URL_SAFE_NO_PAD.encode(proof.to_string())
    }

    async fn enroll(
        &self,
        payload: &Value,
        expected_workspace: &str,
    ) -> Result<RelayCredential, CloudError> {
        let authorization = &payload["authorization"];
        let route = &payload["route"];
        let access_origin = string_field(route, "accessOrigin")?;
        validate_origin(access_origin, self.config.allow_loopback)?;
        let region = string_field(route, "region")?;
        let purpose = authorization["purpose"].as_str().unwrap_or_default();
        if authorization["authVersion"].as_str() != Some(AUTHORIZATION_VERSION)
            || !matches!(purpose, "host_enrollment" | "host_credential_recovery")
            || authorization["hostId"].as_str() != Some(self.config.host_id.as_str())
            || authorization["issuer"].as_str() != Some(self.config.api_origin.as_str())
            || authorization["audience"].as_str() != Some(access_origin)
            || authorization["regionId"].as_str() != Some(region)
        {
            return Err(CloudError::Rejected(
                "Host enrollment authorization binding does not match".into(),
            ));
        }
        let expires = authorization["expiresAtUnixMs"]
            .as_i64()
            .or_else(|| authorization["expiresAtUnixMs"].as_str()?.parse().ok())
            .unwrap_or_default();
        if expires <= now_unix_ms() {
            return Err(CloudError::Rejected(
                "Host enrollment authorization expired".into(),
            ));
        }
        let signing_key = self.identity.authorization_public_key();
        let pq_key = self.identity.pq_public_key();
        let keys = authorization["hostPublicKeys"].as_array().ok_or_else(|| {
            CloudError::Rejected("Host enrollment authorization is missing keys".into())
        })?;
        let keys = keys
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|value| decode_base64(value).ok());
        let binds = |target: &[u8]| keys.clone().any(|value| value == target);
        if !binds(&signing_key) || !binds(pq_key) {
            return Err(CloudError::Rejected(
                "Host enrollment authorization key mismatch".into(),
            ));
        }
        let authorization_id = string_field(authorization, "authorizationId")?;
        let operation_id = string_field(authorization, "operationId")?;
        let workspace_id = string_field(authorization, "workspaceId")?;
        if workspace_id != expected_workspace {
            return Err(CloudError::Rejected(
                "Host enrollment authorization workspace does not match".into(),
            ));
        }

        let enrollment_revision = string_field(authorization, "enrollmentRevision")?;
        let replacing = purpose == "host_credential_recovery";
        let access = access_origin.trim_end_matches('/');
        let host_id = &self.config.host_id;
        let request = if replacing {
            self.http
                .post(encoded_endpoint(
                    access,
                    &["v1", "enrollments", "hosts", host_id.as_str(), "credential"],
                ))
                .header(
                    HOST_PROOF_HEADER,
                    self.host_proof("credential_replacement", authorization_id),
                )
                .json(&json!({ "authorization": authorization }))
        } else {
            let nonce = decode_base64(string_field(authorization, "nonce")?).map_err(|_| {
                CloudError::Protocol("Host enrollment authorization nonce is invalid".into())
            })?;
            let nonce = URL_SAFE_NO_PAD.encode(nonce);
            let signing_key_url = URL_SAFE_NO_PAD.encode(signing_key);
            let proof = format!(
                "{ENROLLMENT_PREFIX}|{authorization_id}|{nonce}|{host_id}|{signing_key_url}|{operation_id}"
            );
            self.http
                .post(format!("{access}/v1/enrollments/hosts"))
                .json(&json!({
                    "authorization": authorization,
                    "operationId": operation_id,
                    "hostId": host_id,
                    "hostSigningPublicKey": STANDARD.encode(signing_key),
                    "hostPqPublicKey": STANDARD.encode(pq_key),
                    "proofSignature": STANDARD.encode(self.identity.sign_external_proof(proof.as_bytes())),
                }))
        };
        let response = request.send().await.map_err(|_| CloudError::Network)?;
        check_response(response.status(), "Access enrollment", false)?;
        let payload: Value = response
            .json()
            .await
            .map_err(|_| CloudError::Protocol("Access enrollment response is invalid".into()))?;
        let status = &payload["status"];
        let credential = &payload["credential"];
        let binding_matches = if replacing {
            payload["revision"].as_str() == Some(enrollment_revision)
        } else {
            status["hostId"].as_str() == Some(host_id)
                && status["workspaceId"].as_str() == Some(workspace_id)
                && status["enrollmentRevision"].as_str() == Some(enrollment_revision)
                && status["operationId"].as_str() == Some(operation_id)
        };
        if !binding_matches {
            return Err(CloudError::Rejected(
                "Access enrollment response binding does not match".into(),
            ));
        }
        if payload["credentialIssued"].as_bool() == Some(false) {
            // Access delivers the secret exactly once. A retry of the same
            // authorization gets a credential-free receipt; report what the
            // operator must do next instead of calling that receipt malformed.
            return Err(CloudError::Rejected(
                "Access already delivered this credential; request a new credential recovery authorization"
                    .into(),
            ));
        }
        let password = string_field(credential, "password")?;
        if credential["hostId"].as_str() != Some(host_id) {
            return Err(CloudError::Rejected(
                "Access relay credential Host does not match".into(),
            ));
        }
        let ws_url = string_field(credential, "wsUrl")?;
        validate_websocket_url(ws_url)?;
        let authority_public_key = string_field(credential, "authorityPublicKey")?;
        validate_authority_key(authority_public_key)?;
        Ok(RelayCredential {
            ws_url: ws_url.into(),
            username: string_field(credential, "username")?.into(),
            password: password.into(),
            node_id: string_field(credential, "nodeId")?.into(),
            incarnation: string_field(credential, "incarnation")?.into(),
            authority_public_key: authority_public_key.into(),
            access_origin: access_origin.into(),
            issuer: self.config.api_origin.clone(),
            workspace_id: workspace_id.into(),
            region: region.into(),
            service: self.config.service.clone(),
            environment: self.config.environment.clone(),
            enrollment_revision: enrollment_revision.into(),
            operation_id: operation_id.into(),
        })
    }
}

/// Whether value is a routing-safe Host id the Hub may enroll with Cloud.
///
/// Cloud enforces the same shared Host id contract as Access and the Hub
/// (`whalerein_proto::validate_id(IdKind::Host)`: 200 bytes, the routing
/// alphabet, not `.`/`..` or backslash), so an id accepted locally is both
/// enrollable and routable. The shared validator also keeps every accepted id
/// usable in HTTP paths.
fn valid_cloud_host_id(value: &str) -> bool {
    crate::http_url::valid_routing_host_id(value)
}

fn validate_origin(origin: &str, allow_loopback: bool) -> Result<(), CloudError> {
    let loopback = if allow_loopback {
        LoopbackHttp::Aliases
    } else {
        LoopbackHttp::Forbidden
    };
    let Ok(url) = validate_http_endpoint(origin, loopback) else {
        return Err(CloudError::Invalid(
            "Cloud service origin must use HTTPS or an enabled loopback HTTP origin".into(),
        ));
    };
    if require_root_path(&url).is_err() || require_no_query_or_fragment(&url).is_err() {
        return Err(CloudError::Invalid(
            "Cloud service origin must use HTTPS or an enabled loopback HTTP origin".into(),
        ));
    }
    Ok(())
}

fn validate_websocket_url(value: &str) -> Result<(), CloudError> {
    // The value is stored verbatim, so validate it verbatim too: the shared
    // grammar rejects raw control/whitespace, and the desktop relay parser
    // refuses the same spelling later. Reject here rather than accept an
    // enrollment the transport can never open.
    whalerein_endpoint::parse_websocket_url(value)
        .map_err(|_| CloudError::Protocol("Access relay WebSocket URL is invalid".into()))?;
    Ok(())
}

fn validate_authority_key(value: &str) -> Result<(), CloudError> {
    STANDARD
        .decode(value.as_bytes())
        .or_else(|_| URL_SAFE_NO_PAD.decode(value.as_bytes()))
        .ok()
        .filter(|bytes| bytes.len() == 32)
        .map(|_| ())
        .ok_or_else(|| CloudError::Protocol("Access relay authority key is invalid".into()))
}

fn string_field<'a>(value: &'a Value, key: &str) -> Result<&'a str, CloudError> {
    value[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CloudError::Protocol(format!("Cloud response field {key} is missing")))
}

fn decode_base64(value: &str) -> Result<Vec<u8>, base64::DecodeError> {
    STANDARD
        .decode(value)
        .or_else(|_| URL_SAFE_NO_PAD.decode(value))
}

async fn parse_candidates_response(
    response: reqwest::Response,
) -> Result<Vec<CandidateNode>, CloudError> {
    let payload: Value = response
        .json()
        .await
        .map_err(|_| CloudError::Protocol("Hub candidates response is invalid".into()))?;
    let candidates = payload
        .get("candidates")
        .cloned()
        .ok_or_else(|| CloudError::Protocol("Hub candidates field is missing".into()))?;
    serde_json::from_value(candidates)
        .map_err(|_| CloudError::Protocol("Hub candidates list is invalid".into()))
}

fn check_response(
    status: reqwest::StatusCode,
    action: &'static str,
    bearer: bool,
) -> Result<(), CloudError> {
    if status.is_success() {
        Ok(())
    } else {
        Err(http_error(status, action, bearer))
    }
}

fn http_error(status: reqwest::StatusCode, action: &'static str, bearer: bool) -> CloudError {
    match status.as_u16() {
        401 if bearer => CloudError::Unauthorized,
        401 | 403 => CloudError::Rejected(format!("{action} was refused")),
        status => CloudError::Http(action, status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, VerifyingKey};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    const HOST: &str = "hub-fixture";
    const BEARER: &str = "account-session-fixture";

    struct Request {
        line: String,
        headers: reqwest::header::HeaderMap,
        body: Vec<u8>,
    }

    async fn receive(listener: &TcpListener) -> (Request, TcpStream) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        loop {
            let mut header = String::new();
            stream.read_line(&mut header).await.unwrap();
            let Some((name, value)) = header.split_once(':') else {
                break;
            };
            headers.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.trim().parse().unwrap(),
            );
        }
        let content_length = headers
            .get(reqwest::header::CONTENT_LENGTH)
            .map(|value| value.to_str().unwrap().parse().unwrap())
            .unwrap_or(0);
        let mut body = vec![0; content_length];
        stream.read_exact(&mut body).await.unwrap();
        (
            Request {
                line,
                headers,
                body,
            },
            stream.into_inner(),
        )
    }

    async fn respond(mut socket: TcpStream, status: &str, body: &Value) {
        let body = body.to_string();
        socket.write_all(format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ).as_bytes()).await.unwrap();
    }

    fn config(origin: &str) -> CloudEnrollmentConfig {
        config_with_host(origin, HOST)
    }

    fn config_with_host(origin: &str, host_id: &str) -> CloudEnrollmentConfig {
        CloudEnrollmentConfig {
            api_origin: origin.into(),
            host_id: host_id.into(),
            display_name: "Local desktop".into(),
            service: "official-local".into(),
            environment: "local".into(),
            allow_loopback: true,
            ca_pem: None,
        }
    }

    async fn fixture() -> (CloudEnrollment, TcpListener, String, HostIdentity) {
        fixture_with_host(HOST).await
    }

    async fn fixture_with_host(
        host_id: &str,
    ) -> (CloudEnrollment, TcpListener, String, HostIdentity) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let identity = HostIdentity::generate();
        let client =
            CloudEnrollment::new(config_with_host(&origin, host_id), identity.clone()).unwrap();
        (client, listener, origin, identity)
    }

    fn verify_proof(request: &Request, identity: &HostIdentity, purpose: &str, subject: &str) {
        verify_proof_for_host(request, identity, purpose, HOST, subject);
    }

    fn verify_proof_for_host(
        request: &Request,
        identity: &HostIdentity,
        purpose: &str,
        host_id: &str,
        subject: &str,
    ) {
        let proof: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(request.headers["x-whalerein-host-proof"].as_bytes())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(proof["hostId"], host_id);
        let time = proof["issuedAt"].as_i64().unwrap();
        assert!((now_unix_ms() - time).abs() < 300_000);
        let nonce = proof["nonce"].as_str().unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(nonce).unwrap().len(), 16);
        let canonical = format!(
            "whalerein/v1/host-proof-v1\n|{purpose}\n|{host_id}\n|{subject}\n|{time}\n|{nonce}"
        );
        let signature = URL_SAFE_NO_PAD
            .decode(proof["signature"].as_str().unwrap())
            .unwrap();
        verify_signature(identity, canonical.as_bytes(), &signature);
    }

    fn verify_signature(identity: &HostIdentity, message: &[u8], signature: &[u8]) {
        let key = VerifyingKey::from_bytes(&identity.authorization_public_key()).unwrap();
        key.verify_strict(message, &Signature::from_slice(signature).unwrap())
            .unwrap();
    }

    fn authorization(origin: &str, identity: &HostIdentity) -> Value {
        authorization_for_host(origin, identity, HOST, "host_enrollment")
    }

    fn authorization_for_host(
        origin: &str,
        identity: &HostIdentity,
        host_id: &str,
        purpose: &str,
    ) -> Value {
        json!({
            "authorization": {
                "authVersion": AUTHORIZATION_VERSION,
                "purpose": purpose,
                "hostId": host_id,
                "audience": origin,
                "issuer": origin,
                "regionId": "local",
                "workspaceId": "workspace-1",
                "authorizationId": "authorization-1",
                "operationId": "operation-1",
                "enrollmentRevision": "1",
                "expiresAtUnixMs": (now_unix_ms() + 60_000).to_string(),
                "hostPublicKeys": [
                    STANDARD.encode(identity.authorization_public_key()),
                    STANDARD.encode(identity.pq_public_key()),
                ],
                "nonce": STANDARD.encode([251, 255]),
            },
            "route": { "accessOrigin": origin, "region": "local" }
        })
    }

    fn access_response() -> Value {
        access_response_for_host(HOST)
    }

    fn access_response_for_host(host_id: &str) -> Value {
        json!({
            "status": {
                "hostId": host_id,
                "workspaceId": "workspace-1",
                "operationId": "operation-1",
                "enrollmentRevision": "1",
            },
            "credential": {
                "hostId": host_id,
                "wsUrl": "wss://access.test/v1/ws",
                "username": format!("host:{host_id}"),
                "password": "relay-fixture",
                "nodeId": "node-1",
                "incarnation": "incarnation-1",
                "authorityPublicKey": STANDARD.encode([1; 32]),
            },
        })
    }

    #[tokio::test]
    async fn bearer_enrollment_exchanges_the_authorization_and_disables_the_host() {
        let (client, listener, origin, identity) = fixture().await;
        let cloud_origin = origin.clone();
        let server = tokio::spawn(async move {
            let (request, socket) = receive(&listener).await;
            assert_eq!(
                request.line,
                "POST /api/hosts/enroll-authorization HTTP/1.1\r\n"
            );
            let subject = format!(
                "{HOST}:{}",
                URL_SAFE_NO_PAD.encode(identity.pq_public_key())
            );
            assert_eq!(request.headers["authorization"], format!("Bearer {BEARER}"));
            verify_proof(&request, &identity, "enroll_authorization", &subject);
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                body,
                json!({
                    "hostId": HOST,
                    "displayName": "Local desktop",
                    "hostSigningPublicKey": STANDARD.encode(identity.authorization_public_key()),
                    "hostPqPublicKey": STANDARD.encode(identity.pq_public_key()),
                })
            );
            let authorization = authorization(&cloud_origin, &identity);
            respond(socket, "200 OK", &authorization).await;

            let (request, socket) = receive(&listener).await;
            assert_eq!(request.line, "POST /v1/enrollments/hosts HTTP/1.1\r\n");
            assert!(!request.headers.contains_key("authorization"));
            assert!(!request.headers.contains_key("x-whalerein-host-proof"));
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["authorization"], authorization["authorization"]);
            assert_eq!(body["hostId"], HOST);
            assert_eq!(body["operationId"], "operation-1");
            assert_eq!(
                body["hostSigningPublicKey"],
                STANDARD.encode(identity.authorization_public_key())
            );
            assert_eq!(
                body["hostPqPublicKey"],
                STANDARD.encode(identity.pq_public_key())
            );
            let key = URL_SAFE_NO_PAD.encode(identity.authorization_public_key());
            let canonical =
                format!("whalerein/v1/enrollment|authorization-1|-_8|{HOST}|{key}|operation-1");
            let signature = STANDARD
                .decode(body["proofSignature"].as_str().unwrap())
                .unwrap();
            verify_signature(&identity, canonical.as_bytes(), &signature);
            respond(socket, "200 OK", &access_response()).await;

            let (request, mut socket) = receive(&listener).await;
            assert_eq!(
                request.line,
                format!("POST /api/hosts/{HOST}/disable HTTP/1.1\r\n")
            );
            assert_eq!(request.headers["authorization"], format!("Bearer {BEARER}"));
            verify_proof(&request, &identity, "disable", HOST);
            assert!(request.body.is_empty());
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
        });

        let credential = client
            .enroll_with_bearer(BEARER, "workspace-1")
            .await
            .unwrap();
        assert_eq!(credential.authority(), "cloud:workspace-1:local");
        assert_eq!(credential.issuer, origin);
        assert_eq!(credential.access_origin, origin);
        assert_eq!(credential.authority_verification_key(), Some([1; 32]));
        assert!(!format!("{credential:?}").contains("relay-fixture"));
        client.disable_host(BEARER).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn bearer_authorization_can_replace_a_credential_for_an_enabled_host() {
        let (client, listener, origin, identity) = fixture().await;
        let server = tokio::spawn(async move {
            let (request, socket) = receive(&listener).await;
            assert_eq!(request.headers["authorization"], format!("Bearer {BEARER}"));
            let mut authorization = authorization(&origin, &identity);
            authorization["authorization"]["purpose"] = json!("host_credential_recovery");
            respond(socket, "200 OK", &authorization).await;

            let (request, socket) = receive(&listener).await;
            assert_eq!(
                request.line,
                format!("POST /v1/enrollments/hosts/{HOST}/credential HTTP/1.1\r\n")
            );
            assert!(!request.headers.contains_key("authorization"));
            verify_proof(
                &request,
                &identity,
                "credential_replacement",
                "authorization-1",
            );
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                body,
                json!({"authorization": authorization["authorization"]})
            );
            respond(
                socket,
                "200 OK",
                &json!({
                    "credential": access_response()["credential"],
                    "state": "enrollment_ready",
                    "revision": "1",
                }),
            )
            .await;
        });

        let credential = client
            .enroll_with_bearer(BEARER, "workspace-1")
            .await
            .unwrap();
        assert_eq!(credential.authority(), "cloud:workspace-1:local");
        assert_eq!(credential.node_id, "node-1");
        assert_eq!(credential.incarnation, "incarnation-1");
        assert_eq!(credential.authority_verification_key(), Some([1; 32]));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn credential_exchange_rejects_a_websocket_url_with_credentials() {
        let (client, listener, origin, identity) = fixture().await;
        let server = tokio::spawn(async move {
            let (request, socket) = receive(&listener).await;
            assert_eq!(request.headers["authorization"], format!("Bearer {BEARER}"));
            let mut authorization = authorization(&origin, &identity);
            authorization["authorization"]["purpose"] = json!("host_credential_recovery");
            respond(socket, "200 OK", &authorization).await;

            let (request, socket) = receive(&listener).await;
            assert!(request
                .line
                .starts_with(&format!("POST /v1/enrollments/hosts/{HOST}/credential ")));
            let mut credential = access_response()["credential"].clone();
            credential["wsUrl"] = json!("wss://fixture-user:fixture-password@access.test/v1/ws");
            respond(
                socket,
                "200 OK",
                &json!({
                    "credential": credential,
                    "state": "enrollment_ready",
                    "revision": "1",
                }),
            )
            .await;
        });

        let error = client
            .enroll_with_bearer(BEARER, "workspace-1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, CloudError::Protocol(_)),
            "credential WebSocket URL must be rejected: {error:?}"
        );
        assert!(!error.to_string().contains("fixture-password"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn credential_replay_is_reported_as_already_delivered_not_a_protocol_fault() {
        let (client, listener, origin, identity) = fixture().await;
        let server = tokio::spawn(async move {
            let (request, socket) = receive(&listener).await;
            assert_eq!(request.headers["authorization"], format!("Bearer {BEARER}"));
            let mut authorization = authorization(&origin, &identity);
            authorization["authorization"]["purpose"] = json!("host_credential_recovery");
            respond(socket, "200 OK", &authorization).await;

            let (request, socket) = receive(&listener).await;
            assert_eq!(
                request.line,
                format!("POST /v1/enrollments/hosts/{HOST}/credential HTTP/1.1\r\n")
            );
            // The prior response was lost after Access committed the one-time
            // credential. Its replay receipt deliberately carries no secret.
            respond(
                socket,
                "200 OK",
                &json!({
                    "credential": {
                        "hostId": HOST,
                        "wsUrl": "",
                        "username": "",
                        "password": ""
                    },
                    "credentialIssued": false,
                    "operationId": "operation-1",
                    "state": "enrollment_ready",
                    "revision": "1",
                }),
            )
            .await;
        });

        let error = client
            .enroll_with_bearer(BEARER, "workspace-1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, CloudError::Rejected(_)),
            "a receipt without a credential is a replay, not malformed protocol data: {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("already delivered"), "{message}");
        assert!(
            message.contains("new credential recovery authorization"),
            "{message}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn credential_exchange_rejects_a_websocket_url_with_surrounding_whitespace() {
        let (client, listener, origin, identity) = fixture().await;
        let server = tokio::spawn(async move {
            let (request, socket) = receive(&listener).await;
            assert_eq!(request.headers["authorization"], format!("Bearer {BEARER}"));
            let mut authorization = authorization(&origin, &identity);
            authorization["authorization"]["purpose"] = json!("host_credential_recovery");
            respond(socket, "200 OK", &authorization).await;

            let (request, socket) = receive(&listener).await;
            assert!(request
                .line
                .starts_with(&format!("POST /v1/enrollments/hosts/{HOST}/credential ")));
            let mut credential = access_response()["credential"].clone();
            credential["wsUrl"] = json!(" wss://access.test/v1/ws ");
            respond(
                socket,
                "200 OK",
                &json!({
                    "credential": credential,
                    "state": "enrollment_ready",
                    "revision": "1",
                }),
            )
            .await;
        });

        let error = client
            .enroll_with_bearer(BEARER, "workspace-1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, CloudError::Protocol(_)),
            "a relay URL with surrounding whitespace must be rejected before it is stored: {error:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn credential_exchange_rejects_an_invalid_authority_key() {
        let (client, listener, origin, identity) = fixture().await;
        let server = tokio::spawn(async move {
            let (request, socket) = receive(&listener).await;
            assert_eq!(request.headers["authorization"], format!("Bearer {BEARER}"));
            let mut authorization = authorization(&origin, &identity);
            authorization["authorization"]["purpose"] = json!("host_credential_recovery");
            respond(socket, "200 OK", &authorization).await;

            let (request, socket) = receive(&listener).await;
            assert!(request
                .line
                .starts_with(&format!("POST /v1/enrollments/hosts/{HOST}/credential ")));
            let mut credential = access_response()["credential"].clone();
            credential["authorityPublicKey"] = json!(STANDARD.encode([1; 31]));
            respond(
                socket,
                "200 OK",
                &json!({
                    "credential": credential,
                    "state": "enrollment_ready",
                    "revision": "1",
                }),
            )
            .await;
        });

        let error = client
            .enroll_with_bearer(BEARER, "workspace-1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, CloudError::Protocol(_)),
            "the authority key must be rejected: {error:?}"
        );
        assert!(!error.to_string().contains("AQEBAQ"));
        server.await.unwrap();
    }

    #[test]
    fn websocket_url_validation_rejects_zero_port() {
        assert!(validate_websocket_url("wss://access.test:0/v1/ws").is_err());
        assert!(validate_websocket_url("ws://access.test:0").is_err());
        assert!(validate_websocket_url("wss://access.test:443/v1/ws").is_ok());
    }

    #[tokio::test]
    async fn account_refusals_are_typed_and_do_not_expose_response_secrets() {
        let (client, listener, _, _) = fixture().await;
        let server = tokio::spawn(async move {
            for status in [
                "401 Unauthorized",
                "403 Forbidden",
                "503 Service Unavailable",
            ] {
                let (_, socket) = receive(&listener).await;
                respond(socket, status, &json!({"error": BEARER})).await;
            }
        });
        assert!(matches!(
            client.enroll_with_bearer(BEARER, "workspace-1").await,
            Err(CloudError::Unauthorized)
        ));
        assert!(matches!(
            client.enroll_with_bearer(BEARER, "workspace-1").await,
            Err(CloudError::Rejected(_))
        ));
        let error = client.disable_host(BEARER).await.unwrap_err();
        assert!(matches!(error, CloudError::Http(_, 503)));
        assert!(!error.to_string().contains(BEARER));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn enrollment_authorization_maps_structured_rejection_codes() {
        let (client, listener, _, _) = fixture().await;
        let cases = [
            (
                "host_quota_exceeded",
                Some(EnrollmentRejection::HostQuotaExceeded),
            ),
            (
                "enrollment_paused",
                Some(EnrollmentRejection::EnrollmentPaused),
            ),
            (
                "host_already_bound",
                Some(EnrollmentRejection::HostAlreadyBound),
            ),
            ("removal_pending", Some(EnrollmentRejection::RemovalPending)),
            (
                "reauthentication_required",
                Some(EnrollmentRejection::ReauthenticationRequired),
            ),
            ("unknown_conflict", None),
        ];
        let codes: Vec<&'static str> = cases.iter().map(|(code, _)| *code).collect();
        let server = tokio::spawn(async move {
            for code in codes {
                let (_, socket) = receive(&listener).await;
                respond(
                    socket,
                    "409 Conflict",
                    &json!({"code": code, "error": BEARER}),
                )
                .await;
            }
        });
        for (_, expected) in cases {
            let error = client
                .enroll_with_bearer(BEARER, "workspace-1")
                .await
                .unwrap_err();
            match expected {
                Some(rejection) => assert!(
                    matches!(error, CloudError::EnrollmentRejected(actual) if actual == rejection),
                    "expected {rejection:?}, got {error:?}"
                ),
                None => assert!(matches!(error, CloudError::Http(_, 409))),
            }
            assert!(!error.to_string().contains(BEARER));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn accepted_disable_is_pending_until_cloud_confirms_enforcement() {
        let (client, listener, _, _) = fixture().await;
        let server = tokio::spawn(async move {
            let (_, socket) = receive(&listener).await;
            respond(socket, "202 Accepted", &json!({"state": "removing"})).await;
        });
        assert!(matches!(
            client.disable_host(BEARER).await,
            Err(CloudError::DisablePending)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unreachable_cloud_requests_return_a_network_error() {
        let (client, listener, _, _) = fixture().await;
        drop(listener);
        assert!(matches!(
            client.enroll_with_bearer(BEARER, "workspace-1").await,
            Err(CloudError::Network)
        ));
        assert!(matches!(
            client.disable_host(BEARER).await,
            Err(CloudError::Network)
        ));
    }

    #[tokio::test]
    async fn authorization_is_bound_to_host_keys_assigned_route_and_expiry() {
        let (client, listener, origin, identity) = fixture().await;
        let server = tokio::spawn(async move {
            for (key, wrong) in [
                (
                    "hostPublicKeys",
                    json!([STANDARD.encode(identity.authorization_public_key())]),
                ),
                ("audience", json!("https://wrong.test")),
                ("workspaceId", json!("workspace-foreign")),
                ("expiresAtUnixMs", json!(1)),
            ] {
                let (_, socket) = receive(&listener).await;
                let mut payload = authorization(&origin, &identity);
                payload["authorization"][key] = wrong;
                respond(socket, "200 OK", &payload).await;
            }
        });
        for _ in 0..4 {
            assert!(matches!(
                client.enroll_with_bearer(BEARER, "workspace-1").await,
                Err(CloudError::Rejected(_))
            ));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn missing_one_time_credential_and_mismatched_access_status_are_refused() {
        let (client, listener, origin, identity) = fixture().await;
        let server = tokio::spawn(async move {
            for omit_credential in [true, false] {
                let (_, socket) = receive(&listener).await;
                respond(socket, "200 OK", &authorization(&origin, &identity)).await;
                let (_, socket) = receive(&listener).await;
                let mut payload = access_response();
                if omit_credential {
                    payload.as_object_mut().unwrap().remove("credential");
                } else {
                    payload["status"]["operationId"] = json!("wrong-operation");
                }
                respond(socket, "200 OK", &payload).await;
            }
        });
        assert!(matches!(
            client.enroll_with_bearer(BEARER, "workspace-1").await,
            Err(CloudError::Protocol(_))
        ));
        assert!(matches!(
            client.enroll_with_bearer(BEARER, "workspace-1").await,
            Err(CloudError::Rejected(_))
        ));
        server.await.unwrap();
    }

    #[test]
    fn origins_require_https_except_in_enabled_local_fixtures() {
        assert!(validate_origin("https://account.test", false).is_ok());
        assert!(validate_origin("https://account.test:0", false).is_err());
        assert!(validate_origin("http://127.0.0.1:8080", true).is_ok());
        assert!(validate_origin("http://[::1]:8080", true).is_ok());
        assert!(validate_origin("http://127.0.0.1:8080", false).is_err());
        assert!(validate_origin("http://account.test", true).is_err());
        assert!(validate_origin("https://account.test/?bad=path", true).is_err());
        assert!(validate_origin("https://account.test/path", true).is_err());
        assert!(validate_origin("https://user:pass@account.test", true).is_err());
        assert!(validate_origin("https://account.test/#fragment", true).is_err());
        assert!(validate_origin("not a URL", true).is_err());
    }

    #[tokio::test]
    async fn probe_candidates_and_route_check_stay_and_switch() {
        let (client, listener, origin, identity) = fixture().await;
        let origin_for_server = origin.clone();
        let server = tokio::spawn(async move {
            // 1. Two healthz probes for node-1
            for _ in 0..PROBES_PER_CANDIDATE {
                let (req, socket) = receive(&listener).await;
                assert!(req.line.starts_with("GET /healthz "));
                respond(socket, "200 OK", &json!({"status": "ok"})).await;
            }
            // 2. route-check returning stay
            let (req, socket) = receive(&listener).await;
            assert!(req.line.starts_with("POST /api/v1/hub/route-check "));
            respond(
                socket,
                "200 OK",
                &json!({
                    "action": "stay",
                    "reason": "hysteresis",
                    "candidates": [{"nodeId": "node-1", "regionId": "region-1", "httpsUrl": origin_for_server}]
                }),
            )
            .await;
            // 3. route-check returning switch + target enrollment
            let (req, socket) = receive(&listener).await;
            assert!(req.line.starts_with("POST /api/v1/hub/route-check "));
            // An idle Host already has an enrollment; migrating it to another
            // node replaces the transport credential and therefore carries a
            // credential-recovery authorization, not a fresh enrollment.
            let mut auth_payload = authorization(&origin_for_server, &identity);
            auth_payload["authorization"]["purpose"] = json!("host_credential_recovery");
            respond(
                socket,
                "200 OK",
                &json!({
                    "action": "switch",
                    "reason": "better_node",
                    "authorization": auth_payload["authorization"],
                    "target": auth_payload["route"],
                    "candidates": []
                }),
            )
            .await;
            // 4. Access credential replacement on the target node
            let (req, socket) = receive(&listener).await;
            assert_eq!(
                req.line,
                format!("POST /v1/enrollments/hosts/{HOST}/credential HTTP/1.1\r\n")
            );
            verify_proof(&req, &identity, "credential_replacement", "authorization-1");
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(
                body,
                json!({"authorization": auth_payload["authorization"]})
            );
            respond(
                socket,
                "200 OK",
                &json!({
                    "credential": access_response()["credential"],
                    "state": "enrollment_ready",
                    "revision": "1",
                }),
            )
            .await;
        });

        let cands = vec![CandidateNode {
            node_id: "node-1".into(),
            region_id: "region-1".into(),
            https_url: origin.clone(),
        }];
        let probes = client.probe_candidates(&cands).await;
        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].node_id, "node-1");
        assert!(probes[0].rtt_ms >= 1);

        let stay = client
            .check_route(&origin, "workspace-1", 0, 0, &probes)
            .await
            .expect("stay decision");
        assert!(matches!(stay, RouteCheckDecision::Stay { reason, .. } if reason == "hysteresis"));

        let switched = client
            .check_route(&origin, "workspace-1", 0, 0, &probes)
            .await
            .expect("switch decision");
        assert!(matches!(
            switched,
            RouteCheckDecision::Switch { reason, credential, .. }
                if reason == "better_node" && credential.node_id == "node-1"
        ));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn probes_keep_a_completed_first_probe_when_the_second_exceeds_the_budget() {
        let (client, listener, origin, _identity) = fixture().await;
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buffer = [0u8; 2048];
                    let _ = socket.read(&mut buffer).await;
                    // The first probe succeeds just inside the 1.5s per-probe
                    // timeout, but the second one cannot finish inside the 2s
                    // total probe budget.
                    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
                    let body = "{\"status\":\"ok\"}";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        let candidate = CandidateNode {
            node_id: "slow-node".into(),
            region_id: "region-1".into(),
            https_url: origin,
        };
        let probes = client.probe_candidates(&[candidate]).await;
        server.abort();
        assert_eq!(
            probes.len(),
            1,
            "a completed probe must survive the second probe's budget overrun"
        );
        assert_eq!(probes[0].node_id, "slow-node");
        assert!(
            probes[0].rtt_ms >= 1000,
            "measured RTT: {}",
            probes[0].rtt_ms
        );
    }

    #[test]
    fn websocket_relay_urls_accept_only_credential_free_ws_endpoints() {
        assert!(validate_websocket_url("ws://127.0.0.1:8080/relay").is_ok());
        assert!(validate_websocket_url("wss://relay.test").is_ok());
        for invalid in [
            "not a url",
            "https://relay.test",
            "ws://relay.test:8080/relay",
            "ws://192.168.1.20:8080/relay",
            "ws://host.test:0/relay",
            "ws://user@relay.test/relay",
            "ws://user:secret@relay.test/relay",
            "ws:///relay.test/v1/ws",
            "wss:///relay.test",
            "ws://\\relay.test/v1/ws",
            "ws://relay.test\\v1/ws",
            " wss://relay.test/v1/ws",
            "wss://relay.test/v1/ws ",
            "wss://relay.test/v1/ws\n",
            "\twss://relay.test",
        ] {
            assert!(
                matches!(
                    validate_websocket_url(invalid),
                    Err(CloudError::Protocol(message))
                        if message == "Access relay WebSocket URL is invalid"
                ),
                "relay URL was accepted: {invalid:?}"
            );
        }
    }

    #[test]
    fn authority_keys_must_decode_to_exactly_thirty_two_bytes() {
        let key = [7u8; 32];
        assert!(validate_authority_key(&STANDARD.encode(key)).is_ok());
        assert!(validate_authority_key(&URL_SAFE_NO_PAD.encode(key)).is_ok());
        for invalid in [
            String::new(),
            "not base64".to_string(),
            STANDARD.encode([7u8; 31]),
            STANDARD.encode([7u8; 33]),
        ] {
            assert!(
                matches!(
                    validate_authority_key(&invalid),
                    Err(CloudError::Protocol(message))
                        if message == "Access relay authority key is invalid"
                ),
                "authority key was accepted: {invalid:?}"
            );
        }
    }

    #[test]
    fn required_response_fields_must_be_non_empty_strings() {
        let payload = json!({"origin": "https://access.test", "empty": "", "count": 3});
        assert_eq!(
            string_field(&payload, "origin").unwrap(),
            "https://access.test"
        );
        for missing in ["empty", "count", "absent"] {
            assert!(matches!(
                string_field(&payload, missing),
                Err(CloudError::Protocol(message))
                    if message == format!("Cloud response field {missing} is missing")
            ));
        }
    }

    #[test]
    fn http_errors_keep_unauthorized_apart_from_generic_refusals() {
        assert!(matches!(
            http_error(reqwest::StatusCode::UNAUTHORIZED, "enrollment", true),
            CloudError::Unauthorized
        ));
        assert!(matches!(
            http_error(reqwest::StatusCode::UNAUTHORIZED, "enrollment", false),
            CloudError::Rejected(_)
        ));
        assert!(matches!(
            http_error(reqwest::StatusCode::FORBIDDEN, "enrollment", true),
            CloudError::Rejected(_)
        ));
        assert!(matches!(
            http_error(
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                "enrollment",
                true
            ),
            CloudError::Http("enrollment", 500)
        ));
        assert!(check_response(reqwest::StatusCode::NO_CONTENT, "enrollment", true).is_ok());
    }

    #[test]
    fn enrollment_configuration_rejects_unsafe_origins_ids_and_ca_material() {
        let identity = HostIdentity::generate();
        let mut invalid_origin = config("http://account.test");
        invalid_origin.allow_loopback = false;
        assert!(matches!(
            CloudEnrollment::new(invalid_origin, identity.clone()),
            Err(CloudError::Invalid(_))
        ));
        for host_id in [
            "", ".", "..", "bad host", "team:mac", "host+1", "host#1", "host*1", "host/1",
            "host\\1", "hôst",
        ] {
            let mut invalid = config("https://account.test");
            invalid.host_id = host_id.to_string();
            assert!(
                matches!(
                    CloudEnrollment::new(invalid, identity.clone()),
                    Err(CloudError::Invalid(_))
                ),
                "Host id was accepted: {host_id:?}"
            );
        }
        let mut invalid_ca = config("https://account.test");
        invalid_ca.ca_pem =
            Some(b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n".to_vec());
        assert!(matches!(
            CloudEnrollment::new(invalid_ca, identity),
            Err(CloudError::Invalid(_))
        ));
    }

    #[test]
    fn enrollment_configuration_accepts_routing_safe_punctuation_host_ids() {
        let identity = HostIdentity::generate();
        for host_id in [
            "host-1",
            "studio.mac",
            "host@1",
            "host=1",
            "host~1",
            "host!1",
            "host,1",
            "team?mac",
            "team%20mac",
            "team&mac",
            "team;mac",
        ] {
            let mut configuration = config("https://account.test");
            configuration.host_id = host_id.to_string();
            assert!(
                CloudEnrollment::new(configuration, identity.clone()).is_ok(),
                "routing-safe Host id was rejected: {host_id:?}"
            );
        }
    }

    #[tokio::test]
    async fn disable_host_percent_encodes_punctuation_host_ids() {
        for (host_id, encoded) in [
            ("team?mac", "team%3Fmac"),
            ("team%20mac", "team%2520mac"),
            ("team&mac", "team%26mac"),
            ("team;mac", "team%3Bmac"),
        ] {
            let (client, listener, _origin, identity) = fixture_with_host(host_id).await;
            let host_for_server = host_id.to_string();
            let server = tokio::spawn(async move {
                let (request, mut socket) = receive(&listener).await;
                assert_eq!(
                    request.line,
                    format!("POST /api/hosts/{encoded}/disable HTTP/1.1\r\n"),
                    "disable path was not encoded as one Host segment"
                );
                assert_eq!(request.headers["authorization"], format!("Bearer {BEARER}"));
                verify_proof_for_host(
                    &request,
                    &identity,
                    "disable",
                    &host_for_server,
                    &host_for_server,
                );
                assert!(request.body.is_empty());
                socket
                    .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                    .await
                    .unwrap();
            });
            client.disable_host(BEARER).await.unwrap();
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn credential_replacement_percent_encodes_punctuation_host_ids() {
        for (host_id, encoded) in [
            ("team?mac", "team%3Fmac"),
            ("team%20mac", "team%2520mac"),
            ("team&mac", "team%26mac"),
            ("team;mac", "team%3Bmac"),
        ] {
            let (client, listener, origin, identity) = fixture_with_host(host_id).await;
            let host_for_server = host_id.to_string();
            let server = tokio::spawn(async move {
                let (request, socket) = receive(&listener).await;
                assert_eq!(
                    request.line,
                    "POST /api/hosts/enroll-authorization HTTP/1.1\r\n"
                );
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["hostId"], host_for_server);
                let subject = format!(
                    "{host_for_server}:{}",
                    URL_SAFE_NO_PAD.encode(identity.pq_public_key())
                );
                verify_proof_for_host(
                    &request,
                    &identity,
                    "enroll_authorization",
                    &host_for_server,
                    &subject,
                );
                respond(
                    socket,
                    "200 OK",
                    &authorization_for_host(
                        &origin,
                        &identity,
                        &host_for_server,
                        "host_credential_recovery",
                    ),
                )
                .await;

                let (request, socket) = receive(&listener).await;
                assert_eq!(
                    request.line,
                    format!("POST /v1/enrollments/hosts/{encoded}/credential HTTP/1.1\r\n"),
                    "credential replacement path was not encoded as one Host segment"
                );
                assert!(!request.headers.contains_key("authorization"));
                verify_proof_for_host(
                    &request,
                    &identity,
                    "credential_replacement",
                    &host_for_server,
                    "authorization-1",
                );
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["authorization"]["hostId"], host_for_server);
                respond(
                    socket,
                    "200 OK",
                    &json!({
                        "credential": access_response_for_host(&host_for_server)["credential"],
                        "state": "enrollment_ready",
                        "revision": "1",
                    }),
                )
                .await;
            });
            let credential = client
                .enroll_with_bearer(BEARER, "workspace-1")
                .await
                .unwrap();
            assert_eq!(credential.username, format!("host:{host_id}"));
            assert_eq!(credential.workspace_id, "workspace-1");
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn candidates_responses_require_a_well_formed_list() {
        let (client, listener, _origin, _identity) = fixture().await;
        let server = tokio::spawn(async move {
            for payload in [json!({}), json!({"candidates": "not-a-list"})] {
                let (_, socket) = receive(&listener).await;
                respond(socket, "200 OK", &payload).await;
            }
        });
        for _ in 0..2 {
            assert!(matches!(
                client.fetch_candidates_with_bearer(BEARER).await,
                Err(CloudError::Protocol(_))
            ));
        }
        server.await.unwrap();
    }
}
