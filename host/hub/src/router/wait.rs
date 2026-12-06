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

fn wait_error(error: AdapterError) -> HubError {
    match error {
        AdapterError::Unsupported => HubError::Unsupported,
        AdapterError::Unauthorized => HubError::SourceUnauthorized,
        AdapterError::ResponseTooLarge => HubError::SourceResponseTooLarge,
        _ => HubError::Adapter("source wait failed".into()),
    }
}
