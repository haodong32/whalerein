use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use tokio::sync::watch;
use whalerein_proto::{HostRequest, RequestKind};

/// Access publishes lease expiry on its broker-authorized Host presence lane.
/// Bind the notice to the complete admitted request, independently of any
/// MQTT connection that happened to observe a command result.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct LeaseScope {
    request: String,
    host: String,
    device: String,
    command: String,
    digest: [u8; 32],
    expires_at: i64,
}

#[derive(serde::Deserialize)]
struct StaleRequest {
    event: String,
    request_id: String,
    host_id: String,
    device_id: String,
    command_id: String,
    digest: String,
    expires_at_unix_ms: i64,
}

impl StaleRequest {
    fn scope(self) -> Option<LeaseScope> {
        if self.event != "request_stale" || self.command_id.is_empty() || self.digest.len() != 64 {
            return None;
        }
        let mut digest = [0; 32];
        hex::decode_to_slice(self.digest, &mut digest).ok()?;
        Some(LeaseScope {
            request: self.request_id,
            host: self.host_id,
            device: self.device_id,
            command: self.command_id,
            digest,
            expires_at: self.expires_at_unix_ms,
        })
    }
}

#[derive(Default)]
pub(super) struct ClientLeases(HashMap<LeaseScope, Weak<watch::Sender<bool>>>);

pub(super) enum LeaseRegistration {
    Tracked(Arc<watch::Sender<bool>>),
    InFlight,
    Untracked,
}

impl ClientLeases {
    pub(super) fn track(&mut self, request: &HostRequest) -> LeaseRegistration {
        let digest = match RequestKind::try_from(request.kind) {
            Ok(RequestKind::Command) if !request.command_id.is_empty() => {
                let Ok(digest) = request.payload_digest.as_slice().try_into() else {
                    return LeaseRegistration::Untracked;
                };
                digest
            }
            // A durable pairing COMMIT can also be forwarded while Access
            // waits for the first acknowledgement. It has no client lease.
            Ok(RequestKind::PairingAuthorize) if request.request_id.starts_with("pair-commit-") => {
                Sha256::digest(&request.body).into()
            }
            _ => return LeaseRegistration::Untracked,
        };
        let scope = LeaseScope {
            request: request.request_id.clone(),
            host: request.host_id.clone(),
            device: request.device_id.clone(),
            command: request.command_id.clone(),
            digest,
            expires_at: request.expires_at_unix_ms,
        };
        self.0.retain(|_, sender| sender.strong_count() > 0);
        let active = self.0.entry(scope).or_default();
        if active.strong_count() > 0 {
            return LeaseRegistration::InFlight;
        }
        let (sender, _) = watch::channel(false);
        let sender = Arc::new(sender);
        *active = Arc::downgrade(&sender);
        LeaseRegistration::Tracked(sender)
    }

    pub(super) fn expire(&self, bytes: &[u8]) {
        let Some(scope) = serde_json::from_slice::<StaleRequest>(bytes)
            .ok()
            .and_then(StaleRequest::scope)
        else {
            return;
        };
        if let Some(sender) = self.0.get(&scope).and_then(Weak::upgrade) {
            sender.send_replace(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn expiry_matches_only_the_complete_request_scope() {
        let mut leases = ClientLeases::default();
        let request = HostRequest {
            request_id: "request".into(),
            host_id: "host".into(),
            device_id: "device".into(),
            command_id: "command".into(),
            kind: RequestKind::Command as i32,
            expires_at_unix_ms: 1234,
            payload_digest: vec![7; 32],
            ..Default::default()
        };
        let sibling = HostRequest {
            request_id: "sibling".into(),
            ..request.clone()
        };
        let LeaseRegistration::Tracked(first) = leases.track(&request) else {
            panic!("first lease")
        };
        let LeaseRegistration::Tracked(independent) = leases.track(&sibling) else {
            panic!("sibling lease")
        };
        assert!(matches!(
            leases.track(&request),
            LeaseRegistration::InFlight
        ));
        assert!(matches!(
            leases.track(&HostRequest {
                kind: RequestKind::Query as i32,
                ..request.clone()
            }),
            LeaseRegistration::Untracked
        ));
        let expiry = json!({"event":"request_stale", "request_id":"request", "host_id":"host",
            "device_id":"device", "command_id":"command", "digest":hex::encode([7; 32]),
            "expires_at_unix_ms":1234});
        for (field, value) in [
            ("event", json!("connection_closed")),
            ("host_id", json!("other")),
            ("device_id", json!("other")),
            ("command_id", json!("other")),
            ("digest", json!(hex::encode([8; 32]))),
            ("digest", json!("x".repeat(64))),
            ("expires_at_unix_ms", json!(1235)),
        ] {
            let mut wrong = expiry.clone();
            wrong[field] = value;
            leases.expire(&serde_json::to_vec(&wrong).unwrap());
            assert!(!*first.borrow());
        }
        leases.expire(&serde_json::to_vec(&expiry).unwrap());
        assert!(*first.borrow());
        assert!(!*independent.borrow());
        drop(first);
        let LeaseRegistration::Tracked(replacement) = leases.track(&request) else {
            panic!("replacement lease")
        };
        assert!(!*replacement.borrow());
    }

    #[test]
    fn an_in_flight_pairing_commit_is_coalesced_until_its_original_reply() {
        let mut leases = ClientLeases::default();
        let commit = HostRequest {
            request_id: "pair-commit-fixture".into(),
            host_id: "host".into(),
            device_id: "device".into(),
            kind: RequestKind::PairingAuthorize as i32,
            body: b"commit body".to_vec(),
            ..Default::default()
        };
        let LeaseRegistration::Tracked(first) = leases.track(&commit) else {
            panic!("first pairing result")
        };
        assert!(matches!(leases.track(&commit), LeaseRegistration::InFlight));
        assert!(matches!(
            leases.track(&HostRequest {
                request_id: "pairing-authorize".into(),
                ..commit.clone()
            }),
            LeaseRegistration::Untracked
        ));
        drop(first);
        assert!(matches!(
            leases.track(&commit),
            LeaseRegistration::Tracked(_)
        ));
    }
}
