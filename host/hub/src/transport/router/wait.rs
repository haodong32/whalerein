//! Scope remote wait cancellation to the exact authenticated observation.

use super::*;
use std::time::Duration;
use tokio::sync::oneshot;
use whalerein_proto::{
    CancelSessionWait, ReadWaitState, SessionWaitResult, SessionWaitState, SessionWaitStateResult,
    WaitSession,
};

#[derive(Clone, Hash, PartialEq, Eq)]
struct WaitKey {
    device: String,
    channel: String,
    session: crate::PublicSessionId,
    wait: String,
}

impl WaitKey {
    fn new(
        request: &HostRequest,
        session: String,
        wait: String,
    ) -> Result<Self, (ErrorCode, String)> {
        if wait.is_empty() || wait.len() > 128 {
            return Err((ErrorCode::InvalidArgument, "invalid wait id".into()));
        }
        Ok(Self {
            device: request.device_id.clone(),
            channel: request.channel_id.clone(),
            session: parse_session(session)?,
            wait,
        })
    }
}

#[derive(Default)]
pub(super) struct ScopedWaits {
    active: Mutex<HashMap<WaitKey, WaitEntry>>,
}

struct WaitEntry {
    connection_ref: String,
    cancel: Option<oneshot::Sender<()>>,
    #[cfg(feature = "test-support")]
    timeout_ms: u64,
    #[cfg(feature = "test-support")]
    expire_result: bool,
}

struct WaitPermit<'a> {
    waits: &'a ScopedWaits,
    key: WaitKey,
}

impl Drop for WaitPermit<'_> {
    fn drop(&mut self) {
        self.waits.active().remove(&self.key);
    }
}

impl ScopedWaits {
    fn active(&self) -> MutexGuard<'_, HashMap<WaitKey, WaitEntry>> {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn begin(
        &self,
        key: WaitKey,
        connection_ref: String,
        timeout: Duration,
    ) -> Result<(WaitPermit<'_>, oneshot::Receiver<()>), (ErrorCode, String)> {
        let mut active = self.active();
        if active.len() >= 128 || active.contains_key(&key) {
            return Err((
                ErrorCode::Conflict,
                "wait is already active or the limit was reached".into(),
            ));
        }
        let (cancel, receiver) = oneshot::channel();
        #[cfg(not(feature = "test-support"))]
        let _ = timeout;
        active.insert(
            key.clone(),
            WaitEntry {
                connection_ref,
                cancel: Some(cancel),
                #[cfg(feature = "test-support")]
                timeout_ms: timeout.as_millis() as u64,
                #[cfg(feature = "test-support")]
                expire_result: false,
            },
        );
        Ok((WaitPermit { waits: self, key }, receiver))
    }

    fn cancel(&self, key: &WaitKey) {
        if let Some(sender) = self
            .active()
            .get_mut(key)
            .and_then(|entry| entry.cancel.take())
        {
            let _ = sender.send(());
        }
    }

    pub(super) fn cancel_devices(&self, devices: &[String]) {
        if !devices.is_empty() {
            self.cancel_matching(|key, _| devices.contains(&key.device));
        }
    }

    pub(super) fn cancel_connection(&self, device: &str, connection_ref: &str) {
        self.cancel_matching(|key, entry| {
            key.device == device && entry.connection_ref == connection_ref
        });
    }

    pub(super) fn cancel_all(&self) {
        self.cancel_matching(|_, _| true);
    }

    fn cancel_matching(&self, matches: impl Fn(&WaitKey, &WaitEntry) -> bool) {
        for (key, entry) in self.active().iter_mut() {
            if matches(key, entry) {
                if let Some(sender) = entry.cancel.take() {
                    let _ = sender.send(());
                }
            }
        }
    }
}

impl HostRouter {
    pub(super) async fn wait_session(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        wait: WaitSession,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        if wait.timeout_ms == 0 || wait.timeout_ms > 60_000 {
            return Err((ErrorCode::InvalidArgument, "invalid wait timeout".into()));
        }
        let remaining = request
            .expires_at_unix_ms
            .saturating_sub(crate::util::now_unix_ms());
        if remaining <= 0 {
            return Err((ErrorCode::Expired, "wait request expired".into()));
        }
        let key = WaitKey::new(request, wait.session_id, wait.wait_id)?;
        let timeout = Duration::from_millis(u64::from(wait.timeout_ms).min(remaining as u64));
        #[cfg(feature = "test-support")]
        let timeout = timeout.min(Duration::from_millis(
            self.fixture_wait_limit_ms.load(Ordering::Relaxed),
        ));
        let (_permit, cancel) =
            self.waits
                .begin(key.clone(), request.connection_ref.clone(), timeout)?;
        let result = self
            .hub
            .wait_session(device, &key.session, timeout, cancel)
            .await;
        self.channel_registry
            .channel_for_watch(&key.channel, &key.device)
            .map_err(|_| {
                (
                    ErrorCode::ChannelReplaced,
                    "wait channel was replaced".into(),
                )
            })?;
        let result = match result {
            Err(error @ (HubError::SourceUnauthorized | HubError::SourceResponseTooLarge)) => {
                return Ok(sealed_source_error(error));
            }
            result => result.map_err(hub_error)?,
        };
        #[cfg(feature = "test-support")]
        if self
            .waits
            .active()
            .get(&key)
            .is_some_and(|entry| entry.expire_result)
        {
            return Err((ErrorCode::Expired, "fixture wait result expired".into()));
        }
        let reason = match result.reason {
            crate::WaitReason::Idle => whalerein_proto::WaitReason::WaitIdle,
            crate::WaitReason::InputRequired => whalerein_proto::WaitReason::WaitInputRequired,
            crate::WaitReason::Timeout => whalerein_proto::WaitReason::WaitTimeout,
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SessionWaitResult(
                SessionWaitResult {
                    session_id: key.session.as_str().into(),
                    wait_id: key.wait,
                    reason: reason as i32,
                    state: Some(wire_state(result.state)),
                },
            )),
            ..Default::default()
        })
    }

    pub(super) fn cancel_session_wait(
        &self,
        request: &HostRequest,
        cancel: CancelSessionWait,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        self.waits
            .cancel(&WaitKey::new(request, cancel.session_id, cancel.wait_id)?);
        Ok(ResponsePayload::default())
    }

    pub(super) async fn read_wait_state(
        &self,
        device: &DeviceId,
        read: ReadWaitState,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = parse_session(read.session_id)?;
        let state = match self.hub.read_wait_state(device, &session).await {
            Err(error @ (HubError::SourceUnauthorized | HubError::SourceResponseTooLarge)) => {
                return Ok(sealed_source_error(error));
            }
            result => result.map_err(hub_error)?,
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SessionWaitStateResult(
                SessionWaitStateResult {
                    session_id: session.as_str().into(),
                    state: Some(wire_state(state)),
                },
            )),
            ..Default::default()
        })
    }
}

#[cfg(feature = "test-support")]
impl HostRouter {
    /// End real source slices sooner in restart scenarios, leaving enough of
    /// the original client deadline to replace the transport.
    pub fn fixture_limit_wait_slices(&self, timeout_ms: u64) -> crate::HubResult<()> {
        if !(1..=60_000).contains(&timeout_ms) {
            return Err(crate::HubError::InvalidRequest(
                "invalid fixture wait limit".into(),
            ));
        }
        self.fixture_wait_limit_ms
            .store(timeout_ms, Ordering::Relaxed);
        Ok(())
    }

    /// Inspect active waits in the isolated relay fixture without exposing the
    /// device identity or any native input.
    pub fn fixture_active_waits(&self) -> Vec<serde_json::Value> {
        self.waits
            .active()
            .iter()
            .map(|(key, entry)| {
                serde_json::json!({
                    "channel": key.channel,
                    "session_id": key.session.as_str(),
                    "timeout_ms": entry.timeout_ms,
                })
            })
            .collect()
    }

    /// Replace the channel carrying the only active wait in the fixture.
    pub fn fixture_close_wait_channel(&self) -> crate::HubResult<()> {
        let key = {
            let active = self.waits.active();
            if active.len() != 1 {
                return Err(crate::HubError::Busy);
            }
            active.keys().next().cloned().expect("one active wait")
        };
        self.channel_registry.close_channel(&key.channel);
        self.waits.cancel(&key);
        Ok(())
    }

    /// Simulate transport expiry of exactly one already-active wait result.
    pub fn fixture_expire_wait_result(&self) -> crate::HubResult<()> {
        let mut active = self.waits.active();
        if active.len() != 1 {
            return Err(crate::HubError::Busy);
        }
        active
            .values_mut()
            .next()
            .expect("one active wait")
            .expire_result = true;
        Ok(())
    }
}

// The encrypted payload identifies a source failure without exposing its
// diagnostic or treating it as a device or channel denial.
fn sealed_source_error(error: HubError) -> ResponsePayload {
    let (code, detail) = hub_error(error);
    ResponsePayload {
        error_code: code as i32,
        error_detail: detail,
        ..Default::default()
    }
}

fn wire_state(state: crate::WaitState) -> SessionWaitState {
    SessionWaitState {
        active: state.active,
        running: state.running,
        queue_available: state.queue_available,
        pending_input: state
            .pending_input
            .into_iter()
            .map(|input| match input {
                crate::WaitInput::Approval => whalerein_proto::InputKind::InputApproval as i32,
                crate::WaitInput::Question => whalerein_proto::InputKind::InputQuestion as i32,
                crate::WaitInput::Other => whalerein_proto::InputKind::InputOther as i32,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_checks_every_part_of_the_wait_identity() {
        let waits = ScopedWaits::default();
        let key = WaitKey {
            device: "device".into(),
            channel: "channel".into(),
            session: crate::PublicSessionId::generate(),
            wait: "wait".into(),
        };
        let timeout = Duration::from_secs(1);
        let (permit, mut receiver) = waits.begin(key.clone(), "conn-1".into(), timeout).unwrap();
        let duplicate = waits.begin(key.clone(), "conn-1".into(), timeout);
        assert!(matches!(duplicate, Err((ErrorCode::Conflict, _))));
        for update in [
            WaitKey {
                device: "other".into(),
                ..key.clone()
            },
            WaitKey {
                channel: "other".into(),
                ..key.clone()
            },
            WaitKey {
                session: crate::PublicSessionId::generate(),
                ..key.clone()
            },
            WaitKey {
                wait: "other".into(),
                ..key.clone()
            },
        ] {
            waits.cancel(&update);
            assert_eq!(
                receiver.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            );
        }
        waits.cancel(&key);
        assert_eq!(receiver.await, Ok(()));
        assert!(waits.begin(key.clone(), "conn-1".into(), timeout).is_err());
        drop(permit);
        assert!(waits.begin(key, "conn-1".into(), timeout).is_ok());
    }

    #[tokio::test]
    async fn revocation_releases_only_waits_owned_by_the_revoked_device() {
        let waits = ScopedWaits::default();
        let revoked = WaitKey {
            device: "revoked".into(),
            channel: "first".into(),
            session: crate::PublicSessionId::generate(),
            wait: "wait".into(),
        };
        let remaining = WaitKey {
            device: "another".into(),
            channel: "second".into(),
            ..revoked.clone()
        };
        let (_first, cancelled) = waits
            .begin(revoked, "conn-1".into(), Duration::from_secs(1))
            .unwrap();
        let (_second, mut active) = waits
            .begin(remaining, "conn-2".into(), Duration::from_secs(1))
            .unwrap();
        waits.cancel_devices(&["revoked".into()]);
        assert_eq!(cancelled.await, Ok(()));
        assert_eq!(active.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        waits.cancel_all();
        assert_eq!(active.await, Ok(()));
    }
}
