//! Low-level endpoint driver for protocol fixtures and integration tooling.

use std::sync::Arc;

use whalerein_crypto::{EstablishedHandshake, HybridIdentity, IncomingHello, Responder};

#[cfg(feature = "protocol-testing")]
use whalerein_crypto::{AuthenticatedResponder, Initiator};

use super::{SecurityError, StaticIdentity};

enum State {
    #[cfg(feature = "protocol-testing")]
    StartInitiator,
    #[cfg(feature = "protocol-testing")]
    AwaitResponder(Initiator),
    #[cfg(feature = "protocol-testing")]
    PeerVerified(Box<AuthenticatedResponder>),
    StartResponder,
    Hello(Vec<u8>),
    AwaitFinish(Responder),
    Finished(Box<EstablishedHandshake>),
    Failed,
}

/// Fixture-only handshake driver. Production paths use the typed handshake
/// states and provide the trusted fingerprint before sending Msg 3.
pub struct HandshakeSession {
    state: State,
    identity: Arc<HybridIdentity>,
    prologue: String,
}

impl HandshakeSession {
    #[cfg(feature = "protocol-testing")]
    pub fn initiator(identity: &StaticIdentity, prologue: &str) -> Result<Self, SecurityError> {
        Ok(Self {
            state: State::StartInitiator,
            identity: identity.signing_handle(),
            prologue: prologue.into(),
        })
    }

    pub fn responder(identity: &StaticIdentity, prologue: &str) -> Result<Self, SecurityError> {
        Ok(Self {
            state: State::StartResponder,
            identity: identity.signing_handle(),
            prologue: prologue.into(),
        })
    }

    #[cfg(any(test, feature = "protocol-testing"))]
    pub fn is_finished(&self) -> bool {
        matches!(self.state, State::Finished(_))
    }

    pub fn write(&mut self, payload: &[u8]) -> Result<Vec<u8>, SecurityError> {
        match std::mem::replace(&mut self.state, State::Failed) {
            #[cfg(feature = "protocol-testing")]
            State::StartInitiator => {
                let (state, message) = Initiator::start(
                    &self.prologue,
                    payload,
                    &whalerein_crypto::EphemeralSeed::generate()?,
                )?;
                self.state = State::AwaitResponder(state);
                Ok(message)
            }
            State::Hello(message) => {
                let (state, message) = IncomingHello::parse(&self.prologue, &message)?
                    .respond(&self.identity, payload)?;
                self.state = State::AwaitFinish(state);
                Ok(message)
            }
            #[cfg(feature = "protocol-testing")]
            State::PeerVerified(peer) => {
                let fingerprint = peer.peer().fingerprint();
                let (state, message) = peer.finish(&fingerprint, &self.identity, payload)?;
                self.state = State::Finished(Box::new(state));
                Ok(message)
            }
            other => {
                self.state = other;
                Err(SecurityError::InvalidState)
            }
        }
    }

    pub fn read(&mut self, message: &[u8]) -> Result<Vec<u8>, SecurityError> {
        match std::mem::replace(&mut self.state, State::Failed) {
            State::StartResponder => {
                let payload = IncomingHello::parse(&self.prologue, message)?
                    .payload()
                    .to_vec();
                self.state = State::Hello(message.to_vec());
                Ok(payload)
            }
            #[cfg(feature = "protocol-testing")]
            State::AwaitResponder(initiator) => {
                let peer = initiator.receive(message)?;
                let payload = peer.payload().to_vec();
                self.state = State::PeerVerified(Box::new(peer));
                Ok(payload)
            }
            State::AwaitFinish(responder) => {
                let (state, payload) = responder.finish(message)?;
                self.state = State::Finished(Box::new(state));
                Ok(payload.to_vec())
            }
            other => {
                self.state = other;
                Err(SecurityError::InvalidState)
            }
        }
    }

    #[cfg(feature = "protocol-testing")]
    pub fn handshake_hash(&self) -> Result<[u8; 32], SecurityError> {
        match &self.state {
            State::Finished(state) => Ok(state.handshake_hash),
            _ => Err(SecurityError::HandshakeIncomplete),
        }
    }

    pub fn split_keys(&mut self) -> Result<([u8; 32], [u8; 32]), SecurityError> {
        match &self.state {
            State::Finished(state) => Ok(state.keys.split_for_test()),
            _ => Err(SecurityError::HandshakeIncomplete),
        }
    }

    pub fn remote_static(&self) -> Option<[u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN]> {
        match &self.state {
            #[cfg(feature = "protocol-testing")]
            State::PeerVerified(state) => Some(*state.peer().as_bytes()),
            State::Finished(state) => Some(*state.peer.as_bytes()),
            _ => None,
        }
    }
}
