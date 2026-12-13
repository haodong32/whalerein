//! Monotonic generation fence for scoping async store operations.

/// Opaque token returned when an async operation begins on a store.
///
/// A store accepts a completion or failure only when its [`OpFence`] still
/// matches the token, preventing stale callbacks from projecting into a new
/// scope or overwriting a newer attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct OpToken(u64);

/// Monotonic generation counter for one async operation slot.
#[derive(Debug, Default)]
pub(crate) struct OpFence {
    generation: u64,
}

impl OpFence {
    /// Start a new operation, invalidating any earlier in-flight token.
    pub(crate) fn begin(&mut self) -> OpToken {
        self.generation = self.generation.wrapping_add(1);
        OpToken(self.generation)
    }

    /// Invalidate every in-flight token (for example, on a scope change).
    pub(crate) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// True only when `token` belongs to the current active generation.
    pub(crate) fn accepts(&self, token: OpToken) -> bool {
        token.0 == self.generation
    }
}
