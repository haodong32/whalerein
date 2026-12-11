//! Pairing prompt, outcome, history, and revocation domain types.

use serde::{Deserialize, Serialize};

/// Pairing prompt shown to the user before msg3 is sent.
///
/// `display_name` and `os_family` are the advisory pre-pair directory preview.
/// They are display-only: never authority, a pin, a prompt decision or stored
/// state, and they default to empty when Access cannot provide them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingPrompt {
    pub host_id: String,
    pub access_url: String,
    pub fingerprint: String,
    pub fingerprint_display: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub os_family: String,
}

/// Whether unconfirmed command identities could be durably recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevocationRetention {
    Recorded,
    Unverified,
}

/// Confirmed revocation and its command-identity retention outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationOutcome {
    pub device_id: String,
    pub retention: RevocationRetention,
}

/// Redacted evidence of a pairing requiring review or having a known outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingHistoryRecord {
    pub claim_id: String,
    pub host_id: String,
    pub fingerprint: String,
    pub status: String,
}

/// Result of a successful pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub host_id: String,
    pub device_id: String,
    pub fingerprint: String,
    pub access_url: String,
    /// Host-assigned opaque grant identity committed by this pairing. Absent
    /// for a legacy Host; it is never derived from a label or fingerprint and
    /// is not rendered in human output or diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_grant_id: Option<String>,
}

pub(super) mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(value))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        hex::decode(text).map_err(serde::de::Error::custom)
    }
}
