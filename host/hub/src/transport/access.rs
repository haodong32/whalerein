//! Host-origin calls to Access.
//!
//! These requests carry no bearer token: the Host signs the documented
//! `host-auth` message with the Ed25519 key it registered in `HostReady`.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;

use super::crypto::HostIdentity;

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    #[error("access request failed: {0}")]
    Transport(String),
    #[error("access rejected the request ({status})")]
    Rejected { status: u16 },
    #[error("access returned an invalid body")]
    InvalidBody,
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
}

impl AccessClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http: reqwest::Client::new(),
        }
    }

    /// Ask Access for one invitation bound to this Host.
    pub async fn create_pairing_invitation(
        &self,
        host_id: &str,
        identity: &HostIdentity,
    ) -> Result<Invitation, AccessError> {
        let signed_at = crate::util::now_unix_ms();
        let message = format!("whalerein/v1/host-auth|invitation|{host_id}||{signed_at}");
        let signature = identity.sign_authorization(message.as_bytes());
        let body = serde_json::json!({
            "hostId": host_id,
            "signedAtUnixMs": signed_at,
            "signature": STANDARD.encode(signature),
        });
        let response = self
            .http
            .post(format!("{}/v1/pairing/invitations", self.base_url))
            .header("content-type", "application/json")
            .header("accept", "application/json")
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
    /// Fetch one reserved ciphertext object as the Host authority.
    pub async fn fetch_relay_object(
        &self,
        object_id: &str,
        identity: &HostIdentity,
    ) -> Result<Vec<u8>, AccessError> {
        let signed_at = crate::util::now_unix_ms();
        let message = format!("whalerein/v1/relay|object|6|{object_id}|{signed_at}");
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
