//! Host error vocabulary shared by the authority, store, grant, registry,
//! inventory, dispatch and watch paths.
//!
//! Errors are deliberately terse: they never carry native identifiers, local
//! paths, endpoint descriptors, pairing secrets or approval guards.

use crate::store::StoreError;
use crate::types::ValueError;

pub type HubResult<T> = Result<T, HubError>;

/// Failure of a Host operation.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    #[error("hub state is already open for this identity")]
    StateLocked,
    #[error("hub is closed")]
    Closed,
    #[error("no service authority is selected")]
    NoAuthority,
    #[error("service authority does not match the requested service mode")]
    AuthorityModeMismatch,
    #[error("device is not authorized in this authority")]
    Unauthorized,
    #[error("device grant is revoked")]
    Revoked,
    #[error("device key is missing or does not match the stored grant; recovery is required")]
    RecoveryRequired,
    #[error("standalone pairing requires an invitation")]
    PairingRequired,
    #[error("pairing invitation is invalid, expired or already redeemed")]
    InvitationInvalid,
    #[error("requested right is not granted")]
    RightDenied,
    #[error("operation is not classified and is denied")]
    UnclassifiedOperation,
    #[error("protocol version {offered} is not supported; expected {expected}")]
    ProtocolMismatch { offered: u32, expected: u32 },
    #[error("operation {0} conflicts with a recorded request")]
    OperationConflict(String),
    #[error("instance not found")]
    InstanceNotFound,
    #[error("instance is not checked by the owner")]
    NotChecked,
    #[error("Agent is offline")]
    Offline,
    #[error("multiple live processes are registered for this Agent")]
    AgentConflict,
    #[error("Agent discovery could not establish a durable profile identity")]
    IdentityUnstable,
    #[error("several eligible source instances require an explicit selection")]
    SelectionRequired,
    #[error("no eligible source instance is available")]
    InstanceUnavailable,
    #[error("session not found")]
    SessionNotFound,
    #[error("target was replaced by a newer runtime incarnation")]
    StaleTarget,
    #[error("session is not visible in the current scope")]
    ScopeDenied,
    #[error("operation is not supported by this instance")]
    Unsupported,
    #[error("attachment not found or closed")]
    AttachmentNotFound,
    #[error("attachment read was rejected: {0}")]
    AttachmentRejected(String),
    #[error("instance is busy")]
    Busy,
    #[error("approval not found, retired or not bound to this instance")]
    ApprovalNotFound,
    #[error("approval digest or version does not match the visible request")]
    ApprovalGuardMismatch,
    #[error("request has expired")]
    Expired,
    #[error("decision or answer was already submitted")]
    AlreadyDecided,
    #[error("question not found, retired or not bound to this instance")]
    QuestionNotFound,
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("store failure: {0}")]
    Store(#[from] StoreError),
    #[error("value error: {0}")]
    ValueError(#[from] ValueError),
    #[error("io failure: {0}")]
    Io(#[from] std::io::Error),
    #[error("source response exceeds the transport budget")]
    SourceResponseTooLarge,
    #[error("source authorization failed")]
    SourceUnauthorized,
    #[error("adapter failure: {0}")]
    Adapter(String),
    #[error("on-disk state was written by a newer Hub version")]
    UnsupportedSchema,
}
