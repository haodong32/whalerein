//! The default Core build has no clock, secret or sink for benchmark capture.

use std::sync::{Arc, OnceLock};

use super::{BenchEvent, Producer, TokenDomain};

pub struct BenchContext;

impl BenchContext {
    pub fn disabled(_: Producer) -> Arc<Self> {
        static DISABLED: OnceLock<Arc<BenchContext>> = OnceLock::new();
        Arc::clone(DISABLED.get_or_init(|| Arc::new(Self)))
    }

    pub fn enabled(&self) -> bool {
        false
    }

    pub fn token(&self, _: TokenDomain, _: &str) -> String {
        String::new()
    }

    pub fn now_ns(&self) -> u64 {
        0
    }

    pub fn emit(&self, _: BenchEvent) {}

    pub fn emit_at(&self, _: BenchEvent, _: u64) {}
}
