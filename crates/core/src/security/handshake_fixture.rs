//! Low-level endpoint driver for protocol fixtures and integration tooling.

use std::sync::Arc;

use whalerein_crypto::{EstablishedHandshake, HybridIdentity, IncomingHello, Responder};

use super::{SecurityError, StaticIdentity};

enum State {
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
    pub fn responder(identity: &StaticIdentity, prologue: &str) -> Result<Self, SecurityError> {
        Ok(Self {
            state: State::StartResponder,
            identity: identity.signing_handle(),
            prologue: prologue.into(),
        })
    }

    #[cfg(test)]
    pub fn is_finished(&self) -> bool {
        matches!(self.state, State::Finished(_))
    }

    pub fn write(&mut self, payload: &[u8]) -> Result<Vec<u8>, SecurityError> {
        match std::mem::replace(&mut self.state, State::Failed) {
            State::Hello(message) => {
                let (state, message) = IncomingHello::parse(&self.prologue, &message)?
                    .respond(&self.identity, payload)?;
                self.state = State::AwaitFinish(state);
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

    pub fn split_keys(&mut self) -> Result<([u8; 32], [u8; 32]), SecurityError> {
        match &self.state {
            State::Finished(state) => Ok(state.keys.split_for_test()),
            _ => Err(SecurityError::HandshakeIncomplete),
        }
    }

    pub fn remote_static(&self) -> Option<[u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN]> {
        match &self.state {
            State::Finished(state) => Some(*state.peer.as_bytes()),
            _ => None,
        }
    }
}
