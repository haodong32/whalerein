//! Cloud Host enrollment client.
//!
//! Mirrors the frozen Node Host contract: one immutable signed intent, a
//! bounded approval poll, then the Access enrollment proof that yields the
//! managed broker credential. No credential is logged or returned by Display.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::transport::crypto::HostIdentity;
use crate::util::now_unix_ms;

const INTENT_PREFIX: &str = "whalerein/host-intent-v1";
const ENROLLMENT_PREFIX: &str = "whalerein/v1/enrollment";
const AUTHORIZATION_PREFIX: &str = "whalerein/v1/ext-auth-v1";
const USER_AGENT: &str = "whalerein-hub";

#[derive(Clone)]
pub struct CloudEnrollmentConfig {
    pub api_origin: String,
    /// Account-service issuer that signs managed scoped authorities.
    pub issuer: String,
    pub host_id: String,
    pub display_name: String,
    pub locale: String,
    pub service: String,
    pub environment: String,
    pub allow_loopback: bool,
    /// Optional PEM root for a private/local Access deployment.
    pub ca_pem: Option<Vec<u8>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EnrollmentIntent {
    pub id: String,
    pub intent_id: String,
    pub approve_url: String,
    pub poll_token: String,
    pub expires_at_unix_ms: i64,
    pub poll_after_ms: u64,
    pub fingerprint: String,
    pub display_fingerprint: String,
    pub state: String,
}

#[derive(Clone)]
pub struct ApprovedEnrollment {
    pub authorization: Value,
    pub route: Value,
    pub operation_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BrokerCredential {
    pub mqtt_url: String,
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

impl std::fmt::Debug for BrokerCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerCredential")
            .field("mqtt_url", &self.mqtt_url)
            .field("username", &self.username)
            .field("region", &self.region)
            .field("operation_id", &self.operation_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct RecoveryIntent {
    pub intent_id: String,
    pub approval_url: String,
    pub poll_token: String,
    pub expires_at_unix_ms: i64,
}

#[derive(Debug, Clone)]
pub struct RecoveryAuthorization {
    pub authorization: Value,
    pub access_origin: String,
}

#[derive(Debug)]
pub enum CloudError {
    Invalid(String),
    Http(u16, String),
    Protocol(String),
    Rejected(String),
}

impl std::fmt::Display for CloudError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(detail) | Self::Protocol(detail) => f.write_str(detail),
            Self::Http(status, detail) => {
                write!(f, "enrollment service returned {status}: {detail}")
            }
            Self::Rejected(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for CloudError {}

pub struct CloudEnrollment {
    http: reqwest::Client,
    config: CloudEnrollmentConfig,
    identity: HostIdentity,
}

impl BrokerCredential {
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
    pub fn new(config: CloudEnrollmentConfig, identity: HostIdentity) -> Result<Self, CloudError> {
        let origin = config.api_origin.trim_end_matches('/').to_string();
        let url = reqwest::Url::parse(&origin)
            .map_err(|_| CloudError::Invalid("Cloud API origin is invalid".into()))?;
        let loopback = matches!(
            url.host_str(),
            Some("127.0.0.1") | Some("localhost") | Some("[::1]")
        );
        if url.scheme() != "https" && !(config.allow_loopback && loopback && url.scheme() == "http")
        {
            return Err(CloudError::Invalid(
                "Cloud API origin must use HTTPS (or loopback with allow_loopback)".into(),
            ));
        }
        if config.host_id.is_empty()
            || config.host_id.len() > 128
            || !config
                .host_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
        {
            return Err(CloudError::Invalid("Host id is invalid".into()));
        }
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(std::time::Duration::from_secs(30));
        if let Some(ca) = &config.ca_pem {
            builder = builder.add_root_certificate(
                reqwest::Certificate::from_pem(ca)
                    .map_err(|error| CloudError::Invalid(error.to_string()))?,
            );
        }
        let http = builder
            .build()
            .map_err(|error| CloudError::Invalid(error.to_string()))?;
        Ok(Self {
            http,
            config: CloudEnrollmentConfig {
                api_origin: origin.clone(),
                issuer: origin,
                ..config
            },
            identity,
        })
    }

    pub fn intent_proof(&self, intent_id: &str, issued_at: &str, nonce: &str) -> String {
        canonical_intent_proof(
            intent_id,
            &self.config.host_id,
            &URL_SAFE_NO_PAD.encode(self.identity.authorization_public_key()),
            &URL_SAFE_NO_PAD.encode(self.identity.pq_public_key()),
            &self.config.service,
            &self.config.environment,
            &self.config.display_name,
            &self.config.locale,
            issued_at,
            nonce,
        )
    }

    pub async fn create_intent(&self) -> Result<EnrollmentIntent, CloudError> {
        let intent_id = URL_SAFE_NO_PAD.encode(random_bytes());
        let issued_at = iso8601(now_unix_ms());
        let nonce = URL_SAFE_NO_PAD.encode(random_bytes());
        let signature = self.intent_proof(&intent_id, &issued_at, &nonce);
        let body = json!({
            "intentId": intent_id,
            "hostId": self.config.host_id,
            "signingKey": URL_SAFE_NO_PAD.encode(self.identity.authorization_public_key()),
            "pqKey": URL_SAFE_NO_PAD.encode(self.identity.pq_public_key()),
            "displayName": self.config.display_name,
            "locale": self.config.locale,
            "service": self.config.service,
            "environment": self.config.environment,
            "proof": {
                "nonce": nonce,
                "issuedAt": issued_at,
                "signature": URL_SAFE_NO_PAD.encode(self.identity.sign_external_proof(signature.as_bytes())),
            },
        });
        let response = self
            .http
            .post(format!(
                "{}/api/enrollment-requests",
                self.config.api_origin
            ))
            .json(&body)
            .send()
            .await
            .map_err(http_error)?;
        let status = response.status();
        let payload: Value = response.json().await.map_err(|error| {
            CloudError::Protocol(format!("approval response is invalid: {error}"))
        })?;
        if !status.is_success() {
            return Err(CloudError::Http(
                status.as_u16(),
                payload
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("approval request failed")
                    .to_string(),
            ));
        }
        let id = payload
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| CloudError::Protocol("approval id is missing".into()))?;
        let poll_token = payload
            .get("pollToken")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| CloudError::Protocol("approval poll token is missing".into()))?;
        let service = payload
            .get("service")
            .and_then(Value::as_str)
            .unwrap_or(&self.config.service);
        let environment = payload
            .get("environment")
            .and_then(Value::as_str)
            .unwrap_or(&self.config.environment);
        if service != self.config.service || environment != self.config.environment {
            return Err(CloudError::Rejected(
                "approval response environment mismatch".into(),
            ));
        }
        let approve_url = payload
            .get("approveUrl")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("{}/approvals/{id}", self.config.api_origin));
        Ok(EnrollmentIntent {
            id: id.to_string(),
            intent_id,
            approve_url,
            poll_token: poll_token.to_string(),
            expires_at_unix_ms: parse_time(payload.get("expiresAt"))
                .unwrap_or_else(|| now_unix_ms() + 10 * 60 * 1000),
            poll_after_ms: payload
                .get("pollAfterMs")
                .and_then(Value::as_u64)
                .unwrap_or(2000)
                .max(100),
            fingerprint: payload
                .get("fingerprint")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            display_fingerprint: payload
                .get("displayFingerprint")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            state: payload
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("awaiting_approval")
                .to_string(),
        })
    }

    pub async fn poll(&self, intent: &EnrollmentIntent) -> Result<ApprovedEnrollment, CloudError> {
        let deadline = intent
            .expires_at_unix_ms
            .min(now_unix_ms() + 10 * 60 * 1000);
        loop {
            if now_unix_ms() >= deadline {
                return Err(CloudError::Rejected("approval request expired".into()));
            }
            let response = self
                .http
                .get(format!(
                    "{}/api/enrollment-requests/{}",
                    self.config.api_origin, intent.id
                ))
                .bearer_auth(&intent.poll_token)
                .send()
                .await
                .map_err(http_error)?;
            let status = response.status();
            let payload: Value = response.json().await.unwrap_or(Value::Null);
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(CloudError::Rejected(
                    "approval poll credential was refused".into(),
                ));
            }
            if !status.is_success() {
                return Err(CloudError::Http(
                    status.as_u16(),
                    payload
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("approval poll failed")
                        .to_string(),
                ));
            }
            match payload.get("state").and_then(Value::as_str) {
                Some("pending") => {
                    tokio::time::sleep(std::time::Duration::from_millis(
                        intent.poll_after_ms.max(100),
                    ))
                    .await;
                }
                Some("denied") => return Err(CloudError::Rejected("approval was denied".into())),
                Some("expired") => {
                    return Err(CloudError::Rejected("approval request expired".into()))
                }
                Some("approved") => return self.validate_approval(&payload),
                Some(other) => {
                    return Err(CloudError::Protocol(format!(
                        "approval state is unknown: {other}"
                    )))
                }
                None => {
                    return Err(CloudError::Protocol(
                        "approval poll response is incomplete".into(),
                    ))
                }
            }
        }
    }

    fn validate_approval(&self, payload: &Value) -> Result<ApprovedEnrollment, CloudError> {
        let authorization = payload
            .get("authorization")
            .cloned()
            .ok_or_else(|| CloudError::Rejected("authorization is missing".into()))?;
        let route = payload
            .get("route")
            .cloned()
            .ok_or_else(|| CloudError::Rejected("assigned route is missing".into()))?;
        if authorization
            .get("authVersion")
            .and_then(Value::as_str)
            .is_some_and(|version| version != AUTHORIZATION_PREFIX)
        {
            return Err(CloudError::Rejected(
                "authorization version is unsupported".into(),
            ));
        }
        if authorization.get("purpose").and_then(Value::as_str) != Some("host_enrollment") {
            return Err(CloudError::Rejected(
                "authorization purpose is not Host enrollment".into(),
            ));
        }
        if authorization.get("hostId").and_then(Value::as_str) != Some(self.config.host_id.as_str())
        {
            return Err(CloudError::Rejected("authorization Host mismatch".into()));
        }
        let access_origin = route
            .get("accessOrigin")
            .and_then(Value::as_str)
            .ok_or_else(|| CloudError::Rejected("route access origin is missing".into()))?;
        if authorization.get("audience").and_then(Value::as_str) != Some(access_origin) {
            return Err(CloudError::Rejected(
                "authorization audience is not the assigned service".into(),
            ));
        }
        let operation_id = authorization
            .get("operationId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| CloudError::Rejected("operation id is missing".into()))?
            .to_string();
        let expires = parse_time(authorization.get("expiresAtUnixMs")).unwrap_or_default();
        if expires <= now_unix_ms() {
            return Err(CloudError::Rejected("authorization expired".into()));
        }
        let keys = authorization
            .get("hostPublicKeys")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let signing = STANDARD.encode(self.identity.authorization_public_key());
        let noise = STANDARD.encode(self.identity.pq_public_key());
        let binds = |target: &str| {
            keys.iter().filter_map(Value::as_str).any(|key| {
                key == target
                    || URL_SAFE_NO_PAD
                        .decode(key)
                        .ok()
                        .is_some_and(|raw| raw == target.as_bytes())
            })
        };
        if !binds(&signing) || !binds(&noise) {
            return Err(CloudError::Rejected(
                "authorization does not bind this Host's keys".into(),
            ));
        }
        Ok(ApprovedEnrollment {
            authorization,
            route,
            operation_id,
        })
    }

    pub async fn enroll(
        &self,
        approved: &ApprovedEnrollment,
    ) -> Result<BrokerCredential, CloudError> {
        let access_origin = approved
            .route
            .get("accessOrigin")
            .and_then(Value::as_str)
            .ok_or_else(|| CloudError::Rejected("route access origin is missing".into()))?;
        let authorization_id = approved
            .authorization
            .get("authorizationId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let nonce = approved
            .authorization
            .get("nonce")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let nonce = STANDARD
            .decode(nonce)
            .or_else(|_| URL_SAFE_NO_PAD.decode(nonce))
            .map(|raw| URL_SAFE_NO_PAD.encode(raw))
            .unwrap_or_default();
        let host_signing = URL_SAFE_NO_PAD.encode(self.identity.authorization_public_key());
        let proof = enrollment_proof(
            authorization_id,
            &nonce,
            &self.config.host_id,
            &host_signing,
            &approved.operation_id,
        );
        let body = json!({
            "authorization": approved.authorization,
            "operationId": approved.operation_id,
            "hostId": self.config.host_id,
            "hostSigningPublicKey": STANDARD.encode(self.identity.authorization_public_key()),
            "hostPqPublicKey": STANDARD.encode(self.identity.pq_public_key()),
            "proofSignature": STANDARD.encode(self.identity.sign_external_proof(proof.as_bytes())),
        });
        let response = self
            .http
            .post(format!("{access_origin}/v1/enrollments/hosts"))
            .json(&body)
            .send()
            .await
            .map_err(http_error)?;
        let status = response.status();
        let payload: Value = response.json().await.unwrap_or(Value::Null);
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(CloudError::Rejected(
                "enrollment authorization was refused".into(),
            ));
        }
        if !status.is_success() {
            return Err(CloudError::Http(
                status.as_u16(),
                format!(
                    "{} {}",
                    payload
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("enrollment failed"),
                    payload
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                ),
            ));
        }
        let status_payload = payload.get("status").cloned().unwrap_or(Value::Null);
        if status_payload.get("hostId").and_then(Value::as_str)
            != Some(self.config.host_id.as_str())
        {
            return Err(CloudError::Rejected(
                "enrollment response Host mismatch".into(),
            ));
        }
        let credential = payload
            .get("credential")
            .cloned()
            .ok_or_else(|| CloudError::Protocol("broker credential is missing".into()))?;
        let mqtt_url = string_field(&credential, "mqttUrl")?;
        let username = string_field(&credential, "username")?;
        let password = string_field(&credential, "password")?;
        Ok(BrokerCredential {
            mqtt_url,
            username,
            password,
            node_id: string_field(&credential, "nodeId").unwrap_or_default(),
            incarnation: string_field(&credential, "incarnation").unwrap_or_default(),
            authority_public_key: string_field(&credential, "authorityPublicKey")
                .unwrap_or_default(),
            access_origin: access_origin.to_string(),
            issuer: self.config.issuer.clone(),
            workspace_id: approved
                .authorization
                .get("workspaceId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            region: approved
                .route
                .get("region")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            service: self.config.service.clone(),
            environment: self.config.environment.clone(),
            enrollment_revision: status_payload
                .get("enrollmentRevision")
                .and_then(Value::as_str)
                .or_else(|| {
                    approved
                        .authorization
                        .get("enrollmentRevision")
                        .and_then(Value::as_str)
                })
                .unwrap_or_default()
                .to_string(),
            operation_id: approved.operation_id.clone(),
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub fn canonical_intent_proof(
    intent_id: &str,
    host_id: &str,
    signing_key: &str,
    noise_key: &str,
    service: &str,
    environment: &str,
    display_name: &str,
    locale: &str,
    issued_at: &str,
    nonce: &str,
) -> String {
    [
        INTENT_PREFIX,
        intent_id,
        host_id,
        signing_key,
        noise_key,
        service,
        environment,
        display_name,
        locale,
        issued_at,
        nonce,
    ]
    .join("\n")
}

pub fn enrollment_proof(
    authorization_id: &str,
    nonce: &str,
    host_id: &str,
    host_signing_key: &str,
    operation_id: &str,
) -> String {
    [
        ENROLLMENT_PREFIX,
        &format!("|{authorization_id}"),
        &format!("|{nonce}"),
        &format!("|{host_id}"),
        &format!("|{host_signing_key}"),
        &format!("|{operation_id}"),
    ]
    .join("")
}

impl CloudEnrollment {
    fn host_proof(&self, purpose: &str, subject: &str) -> Result<String, CloudError> {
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
        Ok(URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&proof).map_err(|error| CloudError::Invalid(error.to_string()))?,
        ))
    }

    pub async fn create_recovery_intent(&self) -> Result<RecoveryIntent, CloudError> {
        let proof = self.host_proof("recovery_intent", &self.config.host_id)?;
        let response = self
            .http
            .post(format!(
                "{}/api/hosts/recovery-intents",
                self.config.api_origin
            ))
            .header("X-Whalerein-Host-Proof", proof)
            .json(&json!({ "host_id": self.config.host_id }))
            .send()
            .await
            .map_err(http_error)?;
        let status = response.status();
        let payload: Value = response.json().await.map_err(http_error)?;
        if !status.is_success() {
            return Err(CloudError::Http(
                status.as_u16(),
                payload
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("recovery intent failed")
                    .to_string(),
            ));
        }
        Ok(RecoveryIntent {
            intent_id: string_field(&payload, "intentId")?,
            approval_url: string_field(&payload, "approvalUrl")?,
            poll_token: string_field(&payload, "pollToken")?,
            expires_at_unix_ms: parse_time(payload.get("expiresAtUnixMs")).unwrap_or_default(),
        })
    }

    pub async fn poll_recovery(
        &self,
        intent: &RecoveryIntent,
    ) -> Result<RecoveryAuthorization, CloudError> {
        let deadline = now_unix_ms() + 600_000;
        let mut delay = 500u64;
        loop {
            if now_unix_ms() >= deadline {
                return Err(CloudError::Rejected("recovery approval timed out".into()));
            }
            let response = self
                .http
                .get(format!(
                    "{}/api/hosts/recovery-intents/{}?token={}",
                    self.config.api_origin,
                    intent.intent_id,
                    urlencode(&intent.poll_token)
                ))
                .send()
                .await
                .map_err(http_error)?;
            if response.status().as_u16() == 401 {
                return Err(CloudError::Rejected(
                    "recovery poll token was refused".into(),
                ));
            }
            let payload: Value = response.json().await.map_err(http_error)?;
            match payload
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "approved" | "delivered" => {
                    let authorization = payload.get("authorization").cloned().ok_or_else(|| {
                        CloudError::Protocol("recovery authorization is missing".into())
                    })?;
                    let access_origin = payload
                        .get("route")
                        .and_then(|route| route.get("accessOrigin"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| CloudError::Protocol("recovery route is missing".into()))?;
                    return Ok(RecoveryAuthorization {
                        authorization,
                        access_origin,
                    });
                }
                "denied" | "expired" | "failed" => {
                    return Err(CloudError::Rejected(
                        "recovery intent was not approved".into(),
                    ));
                }
                _ => {}
            }
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            delay = (delay * 2).min(5_000);
        }
    }

    pub async fn replace_credential(
        &self,
        recovered: &RecoveryAuthorization,
    ) -> Result<BrokerCredential, CloudError> {
        let authorization_id = string_field(&recovered.authorization, "authorizationId")?;
        let proof = self.host_proof("credential_replacement", &authorization_id)?;
        let response = self
            .http
            .post(format!(
                "{}/v1/enrollments/hosts/{}/credential",
                recovered.access_origin.trim_end_matches('/'),
                self.config.host_id
            ))
            .header("X-Whalerein-Host-Proof", proof)
            .json(&json!({ "authorization": recovered.authorization }))
            .send()
            .await
            .map_err(http_error)?;
        let status = response.status();
        let payload: Value = response.json().await.map_err(http_error)?;
        if !status.is_success() {
            return Err(CloudError::Http(
                status.as_u16(),
                payload
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("credential replacement failed")
                    .to_string(),
            ));
        }
        let mut credential = credential_from_json(&payload)?;
        credential.access_origin = recovered.access_origin.clone();
        credential.issuer = self.config.issuer.clone();
        credential.workspace_id = recovered
            .authorization
            .get("workspaceId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        credential.region = recovered
            .authorization
            .get("regionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        credential.service = self.config.service.clone();
        credential.environment = self.config.environment.clone();
        credential.enrollment_revision = recovered
            .authorization
            .get("enrollmentRevision")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        credential.operation_id = recovered
            .authorization
            .get("operationId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(credential)
    }
}

fn string_field(value: &Value, key: &str) -> Result<String, CloudError> {
    let snake = key
        .chars()
        .enumerate()
        .fold(String::new(), |mut out, (index, ch)| {
            if ch.is_ascii_uppercase() {
                if index > 0 {
                    out.push('_');
                }
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch);
            }
            out
        });
    value
        .get(key)
        .or_else(|| value.get(snake))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| CloudError::Protocol(format!("credential field {key} is missing")))
}

fn urlencode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn credential_from_json(payload: &Value) -> Result<BrokerCredential, CloudError> {
    let credential = payload.get("credential").unwrap_or(payload);
    Ok(BrokerCredential {
        mqtt_url: string_field(credential, "mqttUrl")?,
        username: string_field(credential, "username")?,
        password: string_field(credential, "password")?,
        node_id: string_field(credential, "nodeId").unwrap_or_default(),
        incarnation: string_field(credential, "incarnation").unwrap_or_default(),
        authority_public_key: string_field(credential, "authorityPublicKey").unwrap_or_default(),
        access_origin: String::new(),
        issuer: String::new(),
        workspace_id: String::new(),
        region: String::new(),
        service: String::new(),
        environment: String::new(),
        enrollment_revision: String::new(),
        operation_id: String::new(),
    })
}

fn http_error(error: reqwest::Error) -> CloudError {
    use std::error::Error as _;
    let mut detail = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        detail.push_str(": ");
        detail.push_str(&error.to_string());
        source = error.source();
    }
    CloudError::Protocol(format!("enrollment transport failed: {detail}"))
}

fn random_bytes() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    crate::util::fill_random(&mut bytes);
    bytes
}

fn parse_time(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return (number > 0).then_some(number);
    }
    let text = value.as_str()?;
    if let Ok(number) = text.parse::<i64>() {
        return (number > 0).then_some(number);
    }
    // The service uses RFC 3339; parse the fixed UTC form without a date crate.
    let (date, time) = text.split_once('T')?;
    let mut date = date.split('-');
    let year: i64 = date.next()?.parse().ok()?;
    let month: i64 = date.next()?.parse().ok()?;
    let day: i64 = date.next()?.parse().ok()?;
    let time = time.trim_end_matches('Z');
    let mut time = time.split(':');
    let hour: i64 = time.next()?.parse().ok()?;
    let minute: i64 = time.next()?.parse().ok()?;
    let second: i64 = time.next()?.split('.').next()?.parse().ok()?;
    let days = days_from_civil(year, month, day);
    Some(((days * 86_400 + hour * 3_600 + minute * 60 + second) * 1000).max(1))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let adjusted_month = (month + 9) % 12;
    let doy = (153 * adjusted_month + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn iso8601(unix_ms: i64) -> String {
    let seconds = unix_ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let remainder = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        remainder / 3600,
        (remainder % 3600) / 60,
        remainder % 60
    )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_intent_proof_matches_the_frozen_vector() {
        let text = canonical_intent_proof(
            "intent-1",
            "host-1",
            "signing-key",
            "noise-key",
            "service.example",
            "production",
            "My Mac",
            "en",
            "2026-01-01T00:00:00Z",
            "nonce",
        );
        assert_eq!(
            text,
            "whalerein/host-intent-v1\nintent-1\nhost-1\nsigning-key\nnoise-key\nservice.example\nproduction\nMy Mac\nen\n2026-01-01T00:00:00Z\nnonce"
        );
    }

    #[test]
    fn enrollment_proof_is_newline_free_and_ordered() {
        assert_eq!(
            enrollment_proof("a", "n", "h", "k", "op"),
            "whalerein/v1/enrollment|a|n|h|k|op"
        );
    }

    #[test]
    fn utc_time_round_trips() {
        let text = iso8601(1_790_000_000_000);
        assert!(text.ends_with('Z'));
        assert!(parse_time(Some(&json!(text))).is_some());
    }

    #[tokio::test]
    async fn create_poll_and_enroll_yield_a_credential() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let identity = HostIdentity::generate();
        let signing = STANDARD.encode(identity.authorization_public_key());
        let noise = STANDARD.encode(identity.pq_public_key());
        let authorization = json!({
            "authVersion": AUTHORIZATION_PREFIX,
            "purpose": "host_enrollment",
            "hostId": "host-cloud-1",
            "audience": origin,
            "operationId": "op-1",
            "enrollmentRevision": "1",
            "expiresAtUnixMs": now_unix_ms() + 60_000,
            "hostPublicKeys": [signing, noise],
            "nonce": URL_SAFE_NO_PAD.encode([1u8; 16]),
            "signature": STANDARD.encode([2u8; 64]),
        });
        let approved = json!({
            "id": "req-1",
            "hostId": "host-cloud-1",
            "state": "approved",
            "authorization": authorization,
            "route": {"region": "local", "accessOrigin": origin, "expiresAt": now_unix_ms() + 60_000},
        });
        let server = tokio::spawn(async move {
            let mut polls = 0;
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0u8; 32768];
                let read = stream.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let (status, body) = if request.starts_with("POST /api/enrollment-requests ") {
                    (
                        "201 Created",
                        json!({
                            "id": "req-1",
                            "pollToken": "poll-token",
                            "service": "service.example",
                            "environment": "production",
                            "approveUrl": "/approve/req-1",
                            "expiresAt": now_unix_ms() + 120_000,
                            "pollAfterMs": 100,
                            "state": "awaiting_approval",
                        })
                        .to_string(),
                    )
                } else if request.starts_with("GET /api/enrollment-requests/req-1 ") {
                    polls += 1;
                    if polls == 1 {
                        (
                            "200 OK",
                            json!({"id": "req-1", "state": "pending"}).to_string(),
                        )
                    } else {
                        ("200 OK", approved.clone().to_string())
                    }
                } else if request.starts_with("POST /v1/enrollments/hosts ") {
                    (
                        "200 OK",
                        json!({
                            "status": {
                                "hostId": "host-cloud-1",
                                "enrollmentRevision": "1",
                                "hostSigningPublicKey": signing,
                                "hostPqPublicKey": noise,
                            },
                            "credential": {
                                "mqttUrl": "mqtt://127.0.0.1:1883",
                                "username": "host-1",
                                "password": "secret",
                                "nodeId": "node-1",
                                "incarnation": "inc-1",
                                "authorityPublicKey": "authority",
                            },
                        })
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_string())
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });

        let client = CloudEnrollment::new(
            CloudEnrollmentConfig {
                api_origin: origin.clone(),
                issuer: origin,
                host_id: "host-cloud-1".into(),
                display_name: "Local Mac".into(),
                locale: "en".into(),
                service: "service.example".into(),
                environment: "production".into(),
                allow_loopback: true,
                ca_pem: None,
            },
            identity,
        )
        .unwrap();
        let intent = client.create_intent().await.unwrap();
        assert_eq!(intent.poll_token, "poll-token");
        let approved = client.poll(&intent).await.unwrap();
        assert_eq!(approved.operation_id, "op-1");
        let credential = client.enroll(&approved).await.unwrap();
        assert_eq!(credential.username, "host-1");
        assert_eq!(credential.password, "secret");
        assert_eq!(credential.enrollment_revision, "1");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn insecure_origins_and_invalid_hosts_are_refused() {
        let identity = HostIdentity::generate();
        let config = |origin: &str, host: &str| CloudEnrollmentConfig {
            api_origin: origin.into(),
            issuer: origin.into(),
            host_id: host.into(),
            display_name: "Mac".into(),
            locale: "en".into(),
            service: "service".into(),
            environment: "production".into(),
            allow_loopback: false,
            ca_pem: None,
        };
        assert!(matches!(
            CloudEnrollment::new(
                config("http://example.com", "host-1"),
                HostIdentity::generate()
            ),
            Err(CloudError::Invalid(_))
        ));
        assert!(matches!(
            CloudEnrollment::new(config("https://example.com", "bad host"), identity),
            Err(CloudError::Invalid(_))
        ));
    }

    #[test]
    fn approval_validation_refuses_missing_or_wrong_bindings() {
        let identity = HostIdentity::generate();
        let client = CloudEnrollment::new(
            CloudEnrollmentConfig {
                api_origin: "http://127.0.0.1:1".into(),
                issuer: "http://127.0.0.1:1".into(),
                host_id: "host-cloud-1".into(),
                display_name: "Mac".into(),
                locale: "en".into(),
                service: "service".into(),
                environment: "production".into(),
                allow_loopback: true,
                ca_pem: None,
            },
            identity,
        )
        .unwrap();
        let base = json!({
            "authorization": {
                "authVersion": AUTHORIZATION_PREFIX,
                "purpose": "host_enrollment",
                "hostId": "host-cloud-1",
                "audience": "http://127.0.0.1:1",
                "operationId": "op",
                "expiresAtUnixMs": now_unix_ms() + 60_000,
                "hostPublicKeys": [],
            },
            "route": {"accessOrigin": "http://127.0.0.1:1", "region": "local"},
        });
        assert!(client.validate_approval(&base).is_err());

        let mut wrong_purpose = base.clone();
        wrong_purpose["authorization"]["hostPublicKeys"] = json!([]);
        wrong_purpose["authorization"]["purpose"] = json!("other");
        assert!(client.validate_approval(&wrong_purpose).is_err());

        let mut expired = base.clone();
        expired["authorization"]["expiresAtUnixMs"] = json!(1);
        assert!(client.validate_approval(&expired).is_err());

        let mut missing_route = base.clone();
        missing_route.as_object_mut().unwrap().remove("route");
        assert!(client.validate_approval(&missing_route).is_err());

        let mut wrong_audience = base;
        wrong_audience["authorization"]["audience"] = json!("http://other");
        assert!(client.validate_approval(&wrong_audience).is_err());
    }

    #[tokio::test]
    async fn denied_approval_and_refused_enrollment_are_typed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0u8; 16384];
                let read = stream.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let body = if request.starts_with("POST /api/enrollment-requests ") {
                    json!({
                        "id": "req-1",
                        "pollToken": "poll-token",
                        "service": "service",
                        "environment": "production",
                        "expiresAt": now_unix_ms() + 60_000,
                        "pollAfterMs": 100,
                    })
                    .to_string()
                } else {
                    json!({"id": "req-1", "state": "denied"}).to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let client = CloudEnrollment::new(
            CloudEnrollmentConfig {
                api_origin: origin.clone(),
                issuer: origin.clone(),
                host_id: "host-cloud-1".into(),
                display_name: "Mac".into(),
                locale: "en".into(),
                service: "service".into(),
                environment: "production".into(),
                allow_loopback: true,
                ca_pem: None,
            },
            HostIdentity::generate(),
        )
        .unwrap();
        let intent = client.create_intent().await.unwrap();
        assert!(matches!(
            client.poll(&intent).await,
            Err(CloudError::Rejected(_))
        ));
        server.await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 16384];
            let _ = stream.read(&mut buffer).await;
            stream
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let approval = ApprovedEnrollment {
            authorization: json!({"authorizationId": "a", "nonce": "AA"}),
            route: json!({"accessOrigin": origin, "region": "local"}),
            operation_id: "op".into(),
        };
        assert!(matches!(
            client.enroll(&approval).await,
            Err(CloudError::Rejected(_))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn create_failure_and_missing_credential_are_typed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 16384];
            let _ = stream.read(&mut buffer).await;
            stream
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}")
                .await
                .unwrap();
        });
        let client = CloudEnrollment::new(
            CloudEnrollmentConfig {
                api_origin: origin.clone(),
                issuer: origin,
                host_id: "host-cloud-1".into(),
                display_name: "Mac".into(),
                locale: "en".into(),
                service: "service".into(),
                environment: "production".into(),
                allow_loopback: true,
                ca_pem: None,
            },
            HostIdentity::generate(),
        )
        .unwrap();
        assert!(matches!(
            client.create_intent().await,
            Err(CloudError::Http(503, _))
        ));
        server.await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 16384];
            let _ = stream.read(&mut buffer).await;
            let body = json!({"status": {"hostId": "host-cloud-1"}}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let approval = ApprovedEnrollment {
            authorization: json!({"authorizationId": "a", "nonce": "AA"}),
            route: json!({"accessOrigin": origin, "region": "local"}),
            operation_id: "op".into(),
        };
        assert!(matches!(
            client.enroll(&approval).await,
            Err(CloudError::Protocol(_))
        ));
        server.await.unwrap();
    }

    #[test]
    fn snake_case_credential_fields_are_accepted() {
        assert_eq!(
            string_field(&json!({ "mqtt_url": "mqtts://example" }), "mqttUrl").unwrap(),
            "mqtts://example"
        );
        assert!(string_field(&json!({}), "mqttUrl").is_err());
    }

    #[test]
    fn credential_authority_and_bad_times_are_explicit() {
        assert_eq!(parse_time(Some(&json!("not-a-time"))), None);
        assert_eq!(parse_time(Some(&json!(0))), None);
        assert_eq!(parse_time(Some(&json!("0"))), None);
        assert!(CloudError::Http(503, "x".into())
            .to_string()
            .contains("503"));
        assert!(CloudError::Rejected("no".into()).to_string().contains("no"));
    }

    #[tokio::test]
    async fn incomplete_or_wrong_environment_intents_are_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let server = tokio::spawn(async move {
            for body in [
                json!({}).to_string(),
                json!({
                    "id": "req-1",
                    "pollToken": "token",
                    "service": "other",
                    "environment": "production",
                    "expiresAt": now_unix_ms() + 60_000,
                })
                .to_string(),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0u8; 16384];
                let _ = stream.read(&mut buffer).await;
                let response = format!(
                    "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = CloudEnrollment::new(
            CloudEnrollmentConfig {
                api_origin: origin.clone(),
                issuer: origin,
                host_id: "host-cloud-1".into(),
                display_name: "Mac".into(),
                locale: "en".into(),
                service: "service".into(),
                environment: "production".into(),
                allow_loopback: true,
                ca_pem: None,
            },
            HostIdentity::generate(),
        )
        .unwrap();
        assert!(matches!(
            client.create_intent().await,
            Err(CloudError::Protocol(_))
        ));
        assert!(matches!(
            client.create_intent().await,
            Err(CloudError::Rejected(_))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn recovery_round_trip_parses_and_replaces_the_credential() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let access_origin = origin.clone();
        let server = tokio::spawn(async move {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0u8; 16384];
                let _ = stream.read(&mut buffer).await;
                let body = match index {
                    0 => json!({
                        "intent_id": "rcv-1",
                        "approval_url": "https://console.test/recover?intent=rcv-1",
                        "poll_token": "poll-token",
                        "expires_at_unix_ms": now_unix_ms() + 60_000,
                    })
                    .to_string(),
                    1 => json!({
                        "state": "approved",
                        "authorization": {
                            "authorizationId": "auth-1",
                            "workspaceId": "ws-1",
                            "regionId": "local",
                            "enrollmentRevision": "1",
                            "operationId": "op-1",
                        },
                        "route": {"accessOrigin": access_origin},
                    })
                    .to_string(),
                    _ => json!({
                        "credential": {
                            "mqttUrl": "mqtts://access.test:443",
                            "username": "host:host-cloud-1",
                            "password": "secret",
                            "nodeId": "node-1",
                            "incarnation": "inc-1",
                            "authorityPublicKey": "authority",
                        },
                    })
                    .to_string(),
                };
                let status = if index == 0 { "201 Created" } else { "200 OK" };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = CloudEnrollment::new(
            CloudEnrollmentConfig {
                api_origin: origin.clone(),
                issuer: origin.clone(),
                host_id: "host-cloud-1".into(),
                display_name: "Host".into(),
                locale: "en".into(),
                service: "service".into(),
                environment: "local".into(),
                allow_loopback: true,
                ca_pem: None,
            },
            HostIdentity::generate(),
        )
        .unwrap();
        let intent = client.create_recovery_intent().await.unwrap();
        assert_eq!(intent.intent_id, "rcv-1");
        assert_eq!(intent.poll_token, "poll-token");
        let recovered = client.poll_recovery(&intent).await.unwrap();
        assert_eq!(recovered.access_origin, origin);
        let credential = client.replace_credential(&recovered).await.unwrap();
        assert_eq!(credential.mqtt_url, "mqtts://access.test:443");
        assert_eq!(credential.workspace_id, "ws-1");
        assert_eq!(credential.region, "local");
        assert_eq!(credential.access_origin, origin);
        assert_eq!(credential.authority(), "cloud:ws-1:local");
        server.await.unwrap();
    }

    #[test]
    fn recovery_helpers_escape_and_parse() {
        assert_eq!(urlencode("a b/c"), "a%20b%2Fc");
        let credential = credential_from_json(&json!({
            "credential": {
                "mqttUrl": "mqtts://a",
                "username": "u",
                "password": "p",
            }
        }))
        .unwrap();
        assert_eq!(credential.mqtt_url, "mqtts://a");
        assert_eq!(credential.username, "u");
    }

    #[test]
    fn credential_authority_is_workspace_scoped() {
        let credential = BrokerCredential {
            mqtt_url: "mqtts://a".into(),
            username: "u".into(),
            password: "p".into(),
            node_id: String::new(),
            incarnation: String::new(),
            authority_public_key: String::new(),
            access_origin: "https://a".into(),
            issuer: "https://cloud.example".into(),
            workspace_id: "ws-1".into(),
            region: "local".into(),
            service: "s".into(),
            environment: "local".into(),
            enrollment_revision: "1".into(),
            operation_id: "op".into(),
        };
        assert_eq!(credential.authority(), "cloud:ws-1:local");
    }

    #[test]
    fn recovery_proofs_are_stable_and_complete() {
        let intent = canonical_intent_proof(
            "intent-1",
            "host-1",
            "signing",
            "noise",
            "official-local",
            "local",
            "WhaleRein Hub",
            "en",
            "2026-11-30T00:00:00Z",
            "nonce",
        );
        assert!(intent.starts_with("whalerein/host-intent-v1\nintent-1\nhost-1"));
        assert!(intent.ends_with("\nnonce"));
        let enrollment = enrollment_proof("auth-1", "nonce", "host-1", "signing", "op-1");
        assert_eq!(
            enrollment,
            "whalerein/v1/enrollment|auth-1|nonce|host-1|signing|op-1"
        );
    }
}
