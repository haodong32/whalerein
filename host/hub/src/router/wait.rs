//! Authorize passive source wait operations without creating journal entries.

use super::*;
use crate::{WaitObservation, WaitState};
use tokio::sync::oneshot;

struct WaitTarget {
    binding: AuthorityBinding,
    grant: Grant,
    instance: InstanceRow,
    session: SessionRow,
    attached: Arc<AttachedInstance>,
}

impl Hub {
    fn wait_target(&self, device: &DeviceId, id: &PublicSessionId) -> HubResult<WaitTarget> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        let authority = binding.authority.as_str();
        let session = self
            .store
            .session_by_public(authority, id.as_str())?
            .ok_or(HubError::SessionNotFound)?;
        let instance = self.instance_for_session(&binding.authority, &session)?;
        if !session.active || session.incarnation != instance.incarnation {
            return Err(HubError::StaleTarget);
        }
        if !self.inventory.is_visible(authority, &instance, &session)? {
            return Err(HubError::ScopeDenied);
        }
        let attached = self.registry.fence(
            &binding.authority,
            &instance.public_id,
            &instance.incarnation,
            instance.visibility_generation,
        )?;
        Ok(WaitTarget {
            binding,
            grant,
            instance,
            session,
            attached,
        })
    }

    pub(crate) async fn read_wait_state(
        &self,
        device: &DeviceId,
        session: &PublicSessionId,
    ) -> HubResult<WaitState> {
        let target = self.wait_target(device, session)?;
        target.admit()?;
        let _permit = self
            .isolation
            .try_begin_operation(&target.instance.public_id)?;
        let native = NativeSessionId(target.session.native_id.clone());
        let observed = tokio::time::timeout(
            self.isolation.deadline(0),
            target.attached.connection.read_wait_state(&native),
        )
        .await
        .map_err(|_| HubError::Offline)?
        .map_err(wait_error)?;
        target.check(self.wait_target(device, session)?)?;
        Ok(observed)
    }

    pub(crate) async fn wait_session(
        &self,
        device: &DeviceId,
        session: &PublicSessionId,
        timeout: Duration,
        cancel: oneshot::Receiver<()>,
    ) -> HubResult<WaitObservation> {
        let target = self.wait_target(device, session)?;
        target.admit()?;
        let _permit = self
            .isolation
            .try_begin_operation(&target.instance.public_id)?;
        let native = NativeSessionId(target.session.native_id.clone());
        let observed = tokio::time::timeout(
            timeout + Duration::from_millis(250),
            target
                .attached
                .connection
                .wait_session(&native, &random_hex(16), timeout, cancel),
        )
        .await
        .map_err(|_| HubError::Offline)?
        .map_err(wait_error)?;
        target.check(self.wait_target(device, session)?)?;
        Ok(observed)
    }
}

impl WaitTarget {
    fn admit(&self) -> HubResult<()> {
        if !self.instance.capabilities.contains(&OperationKind::Wait) {
            return Err(HubError::Unsupported);
        }
        Ok(())
    }

    // Capability withdrawal applies to new waits. The existing result still
    // has to match its grant and source incarnation before it can leave Hub.
    fn check(&self, current: Self) -> HubResult<()> {
        if self.binding != current.binding
            || self.grant.grant_id != current.grant.grant_id
            || self.instance.visibility_generation != current.instance.visibility_generation
            || self.instance.incarnation != current.instance.incarnation
        {
            return Err(HubError::StaleTarget);
        }
        Ok(())
    }
}

pub(crate) fn wait_error(error: AdapterError) -> HubError {
    match error {
        AdapterError::Unsupported | AdapterError::Rejected(RejectCode::Unsupported) => {
            HubError::Unsupported
        }
        AdapterError::Unauthorized => HubError::SourceUnauthorized,
        AdapterError::ResponseTooLarge | AdapterError::Rejected(RejectCode::PayloadTooLarge) => {
            HubError::SourceResponseTooLarge
        }
        AdapterError::Rejected(RejectCode::NotFound) => HubError::SessionNotFound,
        AdapterError::Rejected(RejectCode::StaleTarget) => HubError::StaleTarget,
        AdapterError::Rejected(RejectCode::Conflict) | AdapterError::Rejected(RejectCode::Busy) => {
            HubError::Busy
        }
        AdapterError::Rejected(RejectCode::Expired) => HubError::Expired,
        AdapterError::Rejected(RejectCode::ScopeDenied) => HubError::ScopeDenied,
        AdapterError::Rejected(RejectCode::InvalidRequest) => {
            HubError::InvalidRequest("invalid_request".into())
        }
        // The RPC rejection carries no protocol numbers; expose the stable class.
        AdapterError::Rejected(RejectCode::ProtocolMismatch) => HubError::ProtocolMismatch {
            offered: 0,
            expected: 0,
        },
        _ => HubError::Adapter("source wait failed".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::AdapterError;
    use crate::error::HubError;
    use crate::transport::router::hub_error;
    use crate::types::RejectCode;
    use whalerein_proto::ErrorCode;

    /// Wait reads preserve the adapter's definite wire class so Core can show
    /// `not_found`/refresh for a gone Session instead of `internal`/retry, while
    /// conflict/stale-target/expired stay retryable and infrastructure errors
    /// remain internal.
    #[test]
    fn wait_start_adapter_outcomes_keep_their_wire_class() {
        for (error, code, detail) in [
            (
                AdapterError::Rejected(RejectCode::NotFound),
                ErrorCode::NotFound,
                "session not found",
            ),
            (
                AdapterError::Rejected(RejectCode::StaleTarget),
                ErrorCode::Conflict,
                "stale target",
            ),
            (
                AdapterError::Rejected(RejectCode::Conflict),
                ErrorCode::Conflict,
                "busy",
            ),
            (
                AdapterError::Rejected(RejectCode::Busy),
                ErrorCode::Conflict,
                "busy",
            ),
            (
                AdapterError::Rejected(RejectCode::Expired),
                ErrorCode::Expired,
                "expired",
            ),
            (
                AdapterError::Rejected(RejectCode::Unsupported),
                ErrorCode::UnsupportedCapability,
                "unsupported",
            ),
            (
                AdapterError::Unsupported,
                ErrorCode::UnsupportedCapability,
                "unsupported",
            ),
            (
                AdapterError::Unauthorized,
                ErrorCode::Unauthorized,
                "source authorization failed",
            ),
            (
                AdapterError::Rejected(RejectCode::ScopeDenied),
                ErrorCode::Forbidden,
                "scope denied",
            ),
            (
                AdapterError::Rejected(RejectCode::PayloadTooLarge),
                ErrorCode::PayloadTooLarge,
                "source response exceeds the transport budget",
            ),
            (
                AdapterError::ResponseTooLarge,
                ErrorCode::PayloadTooLarge,
                "source response exceeds the transport budget",
            ),
            (
                AdapterError::Rejected(RejectCode::InvalidRequest),
                ErrorCode::InvalidArgument,
                "invalid_request",
            ),
            (
                AdapterError::Rejected(RejectCode::ProtocolMismatch),
                ErrorCode::ProtocolVersionIncompatible,
                "protocol version incompatible",
            ),
        ] {
            assert_eq!(
                hub_error(wait_error(error)),
                (code, detail.to_string()),
                "wait error class"
            );
        }
        for error in [
            AdapterError::Transport("socket closed".into()),
            AdapterError::Protocol("bad frame".into()),
            AdapterError::Internal("boom".into()),
            AdapterError::AttachmentRejected("attachment".into()),
            AdapterError::CreateWorkspaceNotFound,
            AdapterError::CreatePresetNotFound,
            AdapterError::Rejected(RejectCode::Internal),
        ] {
            let mapped = wait_error(error);
            assert!(
                matches!(mapped, HubError::Adapter(_)),
                "expected Adapter, got {mapped:?}"
            );
            assert_eq!(hub_error(mapped).0, ErrorCode::Internal);
        }
    }
}
