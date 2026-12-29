//! Pluggable data paths under the relay anchor.
//!
//! The Access WebSocket is the control-plane anchor and the fallback data path.
//! A [`DataPath`] is an optional transport that can carry ordinary query frames
//! and inbound events. Its lifecycle is deliberately independent from the
//! anchor: attaching, failing or closing a direct path never changes
//! [`crate::runtime::ConnectionState`], never recycles the WebSocket and never
//! disturbs a live `watch`. The reverse direction is strict, though: an anchor
//! reconnect (generation advance), a terminal anchor state or an explicit stop
//! detaches any attached direct path before a new session can be used.
//!
//! Phase 1 ships only the seam and the in-memory test path; a real LAN QUIC
//! implementation attaches through the same trait in Phase 2.

// The seam lands before its first production implementation: `cfg(test)` tests
// and the Phase 2 transport attach through it, while Phase 1 wires no direct
// path at all. Keep the documented surface even where the release build has no
// caller yet.
#![allow(dead_code)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use whalerein_proto::{EventEnvelope, HostRequest};

use crate::access::transport::TransportBudget;
use crate::access::{AccessError, PublisherSlot, QueryReply};

/// Which path one in-flight query waiter belongs to.
///
/// The relay path correlates replies by connection generation; the direct path
/// is scoped to a single attached anchor generation, so it matches by request
/// identity only. Keeping the tag on the waiter makes "a path that closed wakes
/// only its own waiters" explicit instead of inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathTag {
    Relay,
    Direct,
}

impl PathTag {
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Relay => "relay",
            Self::Direct => "direct",
        }
    }
}

/// One inbound item produced by a data path and merged into the connection's
/// single dispatch point.
pub(crate) enum DataPathEvent {
    /// Ordered, acknowledged control envelope.
    Event(EventEnvelope),
    /// Fire-and-forget derived preview.
    Live(EventEnvelope),
    /// Correlated reply for a query published on this path.
    QueryReply(QueryReply),
    /// The path can no longer carry traffic. Only the direct path slot and its
    /// waiters are affected; the relay anchor keeps running.
    Closed,
}

/// One boxed publish future. The trait is object-safe so `HostConnection` can
/// hold a `dyn DataPath`.
pub(crate) type PublishQueryFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), AccessError>> + Send + 'a>>;

/// A narrow transport seam: publish one query and report path capability.
///
/// Deliberately minimal. The relay anchor owns connection lifecycle, presence,
/// reauthentication and durable lanes; a data path only publishes correlated
/// queries and, for the Hub side, pushes events. Inbound traffic always reaches
/// the connection through the event stream captured by
/// [`super::HostConnection::attach_direct_path`], which keeps one dispatch point
/// for relay and direct frames.
pub(crate) trait DataPath: Send + Sync {
    /// Path name for desensitized diagnostics (`"relay"` / `"direct"`).
    fn kind(&self) -> &'static str;
    /// Whether the path can currently carry traffic. A closed or disconnected
    /// direct path returns `false` immediately.
    fn is_usable(&self) -> bool;
    /// Suggested largest single inline payload (encoded bytes) for this path.
    /// `None` is never needed: a path always reports its own bound.
    fn max_inline_bytes(&self) -> usize;
    /// Publish one ordinary query (never a `HANDSHAKE`; handshakes are pinned to
    /// the relay anchor). The future resolves once the frame is handed to the
    /// path, not when the reply arrives.
    fn publish_query(&self, request: HostRequest, deadline_unix_ms: u64) -> PublishQueryFuture<'_>;
    /// Close the path. Idempotent and non-blocking; must not touch the anchor.
    fn close(&self);
}

/// The relay anchor exposed as a [`DataPath`].
///
/// The WebSocket loop owns the live socket; this handle answers capability and
/// fallback questions from the one `PublisherSlot` the loop fills on every
/// subscribed generation. It is also used by tests as the proof that control
/// plane traffic and relay fallback behave exactly as before.
pub(crate) struct RelayAnchorPath {
    publisher: Arc<PublisherSlot>,
    max_inline_bytes: usize,
}

impl RelayAnchorPath {
    pub(crate) fn new(publisher: Arc<PublisherSlot>, budget: &TransportBudget) -> Self {
        Self {
            publisher,
            max_inline_bytes: usize::try_from(budget.inline_request_bytes()).unwrap_or(usize::MAX),
        }
    }
}

impl DataPath for RelayAnchorPath {
    fn kind(&self) -> &'static str {
        "relay"
    }

    fn is_usable(&self) -> bool {
        self.publisher.get().is_some()
    }

    fn max_inline_bytes(&self) -> usize {
        self.max_inline_bytes
    }

    fn publish_query(
        &self,
        request: HostRequest,
        _deadline_unix_ms: u64,
    ) -> PublishQueryFuture<'_> {
        Box::pin(async move {
            let Some(publisher) = self.publisher.get() else {
                return Err(AccessError::transport("WebSocket query lane is not ready"));
            };
            publisher.publish(&request).await.map(|_| ())
        })
    }

    fn close(&self) {
        // The anchor is owned by the WebSocket loop. A data-path close never
        // tears down the relay socket: that would defeat the anchor invariant.
    }
}
