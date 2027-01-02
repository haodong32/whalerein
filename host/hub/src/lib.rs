//! WhaleRein Hub host.
//!
//! One Hub manages one service authority at a time. Within that authority it
//! owns the checked-instance set, the routing catalog, opaque public session
//! and approval identities, the durable command journal and the adapter
//! connections. Agent products and their sessions keep their own lifetime.
//!
//! The Host keeps grants, the journal, registry state and inventory private to
//! itself. Adapters receive one exact native command or native request; they
//! never see authority state, public identifiers or receipts.

pub mod adapter;
pub mod approval;
pub mod authority;
pub mod cloud;
pub mod error;
pub mod grants;
pub mod http_url;
pub mod inventory;
pub mod isolation;
pub mod lock;
pub mod observe;
pub mod question;
pub mod registry;
pub mod remote_fs;
pub mod router;
pub mod runtime;
mod state_acl;
pub mod store;
#[cfg(any(test, feature = "test-support"))]
pub mod synthetic;
pub mod transport;
pub mod types;
pub mod util;

pub use adapter::{
    AdapterError, AgentAdapter, AgentCandidate, AgentConnection, AttachedInstance, CreateRequest,
    CreatedSession, EndpointRef, InstallState, ModelCatalog, ModelGroup, ModelOption,
    ModelProviderFailure, SourceAttachment, SourceAttachmentChunk, SourceFeatures, WatchStream,
};
pub use authority::{AuthorityBinding, AuthorityManager, AuthorityNamespace};
pub use error::{HubError, HubResult};
pub use grants::{Grant, Grants, PublicKeyRef};
pub use inventory::{Inventory, InventoryApply};
pub use isolation::{Isolation, IsolationConfig};
pub use lock::StateLock;
pub use registry::{RegisteredInstance, Registry};
pub use router::{
    Catalog, CatalogInstance, CatalogSelection, DiscoveredSource, Hub, HubConfig, InventoryRefresh,
    JournalLookup, OperationPayload, OperationReceipt, OperationTarget, OwnerAgentIncarnation,
    ReceiptState, RoutedApproval, RoutedEvent, RoutedOperation, RoutedQuestion, ServiceStatus,
    SessionList, VisibleSession, WatchHandle,
};
pub use store::{Availability, JournalState, Store, StoreError};
#[cfg(any(test, feature = "test-support"))]
pub use synthetic::{
    session as synthetic_session, Gate, InventoryMode, SyntheticAdapter, SyntheticInstanceSpec,
};
pub use transport::router::OwnerSnapshot;
pub use types::*;
pub use util::summarize_tool_arguments;
