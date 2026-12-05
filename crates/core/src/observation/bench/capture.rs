//! Benchmark capture, tokenization, and record validation.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value};

use super::{BenchEvent, Producer, TokenDomain};

/// Version of the observation envelope and event manifest.
pub const SCHEMA_VERSION: u64 = 1;
/// Manifest name used by the cross-language contract.
pub const MANIFEST_NAME: &str = "whalerein/latency-observation";

/// Field names that must never appear in a fact. They would carry content,
/// credentials, cursors or raw identities.
pub const FORBIDDEN_FIELDS: &[&str] = &[
    "text",
    "payload",
    "body",
    "ciphertext",
    "token",
    "secret",
    "key",
    "cursor",
    "host_id",
    "session_id",
    "device_id",
    "approval",
    "path",
];

/// Capture mode owned by the benchmark composition root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchMode {
    Off,
    Aggregate,
    Trace,
}

impl BenchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Aggregate => "aggregate",
            Self::Trace => "trace",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "aggregate" => Some(Self::Aggregate),
            "trace" => Some(Self::Trace),
            _ => None,
        }
    }

    pub fn captures(self) -> bool {
        self == Self::Trace
    }
}

/// Decode an encoded capture key: even-length hex or standard base64.
pub fn decode_capture_key(value: &str) -> Result<Vec<u8>, BenchViolation> {
    let value = value.trim();
    if value.is_empty() {
        return Err(BenchViolation::InvalidEnvelope("capture key is empty"));
    }
    let bytes =
        if value.len().is_multiple_of(2) && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            hex::decode(value).map_err(|_| BenchViolation::InvalidEnvelope("capture key hex"))?
        } else {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(value)
                .map_err(|_| BenchViolation::InvalidEnvelope("capture key base64"))?
        };
    if bytes.is_empty() {
        return Err(BenchViolation::InvalidEnvelope("capture key is empty"));
    }
    Ok(bytes)
}

/// HMAC-SHA256 tokenizer. The capture key is ephemeral and never leaves the
/// fixture/process composition root.
#[derive(Clone)]
pub struct BenchTokenizer {
    key: Arc<[u8]>,
}

impl BenchTokenizer {
    pub fn new(key: &[u8]) -> Self {
        Self {
            key: Arc::from(key.to_vec().into_boxed_slice()),
        }
    }

    /// Decode a capture key supplied as lowercase/uppercase hex or standard
    /// base64. Empty or malformed keys are rejected so a capture cannot
    /// accidentally fall back to a predictable token.
    pub fn from_encoded_key(value: &str) -> Result<Self, BenchViolation> {
        Ok(Self::new(&decode_capture_key(value)?))
    }

    /// Opaque, stable token: `hex(HMAC-SHA256(key, domain || 0 || raw)[..16])`.
    pub fn token(&self, domain: TokenDomain, raw: &str) -> String {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC accepts any key");
        mac.update(b"whalerein/latency-token/v1");
        mac.update(&[0]);
        mac.update(domain.as_str().as_bytes());
        mac.update(&[0]);
        mac.update(raw.as_bytes());
        let digest = mac.finalize().into_bytes();
        hex::encode(&digest[..16])
    }
}

/// A monotonic nanosecond clock. Production uses the Linux kernel
/// `CLOCK_MONOTONIC`; the non-Linux implementation is a documented
/// process-relative fallback for tests and development. Bench capture is
/// rejected on non-Linux because the contract requires one kernel-boot epoch.
pub trait BenchClock: Send + Sync {
    fn now_ns(&self) -> u64;
}

/// Kernel-clock reader.
#[derive(Debug, Default)]
pub struct KernelMonotonicClock;

impl BenchClock for KernelMonotonicClock {
    fn now_ns(&self) -> u64 {
        kernel_monotonic_ns()
    }
}

#[cfg(target_os = "linux")]
fn kernel_monotonic_ns() -> u64 {
    let mut reading = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `reading` is a valid `timespec` and CLOCK_MONOTONIC is a valid
    // clock id. A failed read cannot be represented; report 0 so a duration is
    // unavailable rather than invented.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut reading) };
    if status != 0 || reading.tv_sec < 0 {
        return 0;
    }
    (reading.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(reading.tv_nsec as u64)
}

/// Portable fallback: process-relative nanoseconds since the first read.
/// This is deliberately not a kernel-boot epoch; bench capture is rejected on
/// platforms without `CLOCK_MONOTONIC`.
#[cfg(not(target_os = "linux"))]
fn kernel_monotonic_ns() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(Instant::now);
    origin.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

/// Deterministic clock for contract tests.
#[derive(Debug, Default)]
pub struct ManualClock {
    now_ns: AtomicU64,
}

impl ManualClock {
    pub fn new(now_ns: u64) -> Self {
        Self {
            now_ns: AtomicU64::new(now_ns),
        }
    }

    pub fn advance(&self, delta_ns: u64) {
        self.now_ns.fetch_add(delta_ns, Ordering::SeqCst);
    }

    pub fn set(&self, now_ns: u64) {
        self.now_ns.store(now_ns, Ordering::SeqCst);
    }
}

impl BenchClock for ManualClock {
    fn now_ns(&self) -> u64 {
        self.now_ns.load(Ordering::SeqCst)
    }
}

/// Receives complete typed records. Implementations must return promptly and
/// must not panic; a full, stalled or failed outlet drops the record and owns
/// the loss counter.
pub trait BenchSink: Send + Sync {
    fn emit(&self, record: BenchRecord);
}

/// Drops every record. Used by `off`, `aggregate` and tests that only exercise
/// emission semantics.
#[derive(Debug, Default)]
pub struct NullSink;

impl BenchSink for NullSink {
    fn emit(&self, _record: BenchRecord) {}
}

/// Test sink that retains accepted records.
#[derive(Debug, Default)]
pub struct CapturingSink {
    records: std::sync::Mutex<Vec<BenchRecord>>,
}

impl CapturingSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> Vec<BenchRecord> {
        self.records.lock().expect("capturing sink mutex").clone()
    }

    pub fn events(&self) -> Vec<BenchEvent> {
        self.records()
            .into_iter()
            .map(|record| record.event)
            .collect()
    }

    pub fn len(&self) -> usize {
        self.records.lock().expect("capturing sink mutex").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl BenchSink for CapturingSink {
    fn emit(&self, record: BenchRecord) {
        self.records
            .lock()
            .expect("capturing sink mutex")
            .push(record);
    }
}

struct BenchInner {
    run_id: String,
    lifetime: String,
    mode: BenchMode,
    tokenizer: BenchTokenizer,
    sink: Arc<dyn BenchSink>,
    clock: Arc<dyn BenchClock>,
    seq: AtomicU64,
    write_ordinal: AtomicU64,
}

/// Shared observation context for one process lifetime.
///
/// `run_id`, `lifetime`, tokenizer, sink, clock and sequence counter are shared
/// by every producer role in the process. [`BenchContext::for_producer`] keeps
/// the same outlet and lifetime while changing only the role stamped on each
/// record, which is how Core and CLI facts join one process.
#[derive(Clone)]
pub struct BenchContext {
    inner: Arc<BenchInner>,
    producer: Producer,
}

impl BenchContext {
    pub fn new(
        run_id: impl Into<String>,
        lifetime: impl Into<String>,
        producer: Producer,
        mode: BenchMode,
        capture_key: &[u8],
        sink: Arc<dyn BenchSink>,
    ) -> Arc<Self> {
        Self::with_clock(
            run_id,
            lifetime,
            producer,
            mode,
            capture_key,
            sink,
            Arc::new(KernelMonotonicClock),
        )
    }

    pub fn with_clock(
        run_id: impl Into<String>,
        lifetime: impl Into<String>,
        producer: Producer,
        mode: BenchMode,
        capture_key: &[u8],
        sink: Arc<dyn BenchSink>,
        clock: Arc<dyn BenchClock>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(BenchInner {
                run_id: run_id.into(),
                lifetime: lifetime.into(),
                mode,
                tokenizer: BenchTokenizer::new(capture_key),
                sink,
                clock,
                seq: AtomicU64::new(0),
                write_ordinal: AtomicU64::new(0),
            }),
            producer,
        })
    }

    /// A context that never emits. The disabled path allocates no writer and
    /// no platform clock dependency.
    pub fn disabled(producer: Producer) -> Arc<Self> {
        Self::with_clock(
            String::new(),
            String::new(),
            producer,
            BenchMode::Off,
            b"disabled",
            Arc::new(NullSink),
            Arc::new(ManualClock::default()),
        )
    }

    pub fn mode(&self) -> BenchMode {
        self.inner.mode
    }

    pub fn enabled(&self) -> bool {
        self.inner.mode == BenchMode::Trace
    }

    pub fn producer(&self) -> Producer {
        self.producer
    }

    pub fn run_id(&self) -> &str {
        &self.inner.run_id
    }

    pub fn lifetime(&self) -> &str {
        &self.inner.lifetime
    }

    pub fn tokenizer(&self) -> &BenchTokenizer {
        &self.inner.tokenizer
    }

    pub fn token(&self, domain: TokenDomain, raw: &str) -> String {
        if !self.enabled() {
            return String::new();
        }
        self.inner.tokenizer.token(domain, raw)
    }

    /// Current boundary reading, or 0 when the clock degraded. Never panics.
    pub fn now_ns(&self) -> u64 {
        self.inner.clock.now_ns()
    }

    /// Next process-lifetime write ordinal. Shared by every CLI write stamp.
    pub fn next_write_ordinal(&self) -> u64 {
        self.inner.write_ordinal.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Same outlet, lifetime, clock and sequence stream with a different
    /// producer role.
    pub fn for_producer(&self, producer: Producer) -> Arc<Self> {
        Arc::new(Self {
            inner: self.inner.clone(),
            producer,
        })
    }

    /// Emit one fact at the current boundary. A wrong-producer, `off` or
    /// `aggregate` context silently drops the fact. Never panics or blocks.
    pub fn emit(&self, event: BenchEvent) {
        if !self.enabled() || !event.producers().contains(&self.producer) {
            return;
        }
        let ts = self.now_ns();
        self.emit_at(event, ts);
    }

    /// Emit a fact whose boundary timestamp was captured earlier (for example
    /// a milestone recorded before the Watch identity was known).
    pub fn emit_at(&self, event: BenchEvent, ts: u64) {
        if !self.enabled() || !event.producers().contains(&self.producer) {
            return;
        }
        let seq = self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.sink.emit(BenchRecord {
            v: SCHEMA_VERSION,
            run: self.inner.run_id.clone(),
            producer: self.producer,
            lifetime: self.inner.lifetime.clone(),
            seq,
            ts,
            event,
        });
    }
}

/// One emitted fact with its common header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchRecord {
    pub v: u64,
    pub run: String,
    pub producer: Producer,
    pub lifetime: String,
    pub seq: u64,
    pub ts: u64,
    pub event: BenchEvent,
}

#[derive(Serialize)]
struct WireRecord<'a> {
    v: u64,
    run: &'a str,
    producer: Producer,
    lifetime: &'a str,
    seq: u64,
    ts: u64,
    #[serde(flatten)]
    event: &'a BenchEvent,
}

impl BenchRecord {
    /// NDJSON line body without the trailing newline. Serialization of a
    /// validated typed value cannot fail; a failure yields an empty buffer
    /// rather than a panic.
    pub fn to_vec(&self) -> Vec<u8> {
        serde_json::to_vec(&WireRecord {
            v: self.v,
            run: &self.run,
            producer: self.producer,
            lifetime: &self.lifetime,
            seq: self.seq,
            ts: self.ts,
            event: &self.event,
        })
        .unwrap_or_default()
    }

    pub fn to_json(&self) -> Value {
        serde_json::from_slice(&self.to_vec()).unwrap_or(Value::Null)
    }

    /// Validate the header, producer role and typed data of this record.
    pub fn validate(&self) -> Result<(), BenchViolation> {
        if self.v != SCHEMA_VERSION {
            return Err(BenchViolation::InvalidEnvelope("schema version"));
        }
        if self.run.is_empty() || self.lifetime.is_empty() {
            return Err(BenchViolation::InvalidEnvelope("run or lifetime"));
        }
        if !self.event.producers().contains(&self.producer) {
            return Err(BenchViolation::WrongProducer {
                event: self.event.name().to_owned(),
                producer: self.producer.as_str().to_owned(),
            });
        }
        Ok(())
    }
}

/// Reasons a record is rejected by the manifest-shaped validator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchViolation {
    /// The envelope is missing, malformed or exceeds the schema.
    InvalidEnvelope(&'static str),
    /// A timestamp before the shared clock origin is never valid.
    NegativeTimestamp,
    /// Event name is not in the manifest.
    UnknownEvent(String),
    /// The event is owned by a different producer role.
    WrongProducer { event: String, producer: String },
    /// A content or identity field forbidden by the contract.
    ForbiddenField(String),
    /// A data object failed typed, enum or required-field validation.
    InvalidData(String),
}

impl std::fmt::Display for BenchViolation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidEnvelope(detail) => {
                write!(formatter, "invalid observation envelope: {detail}")
            }
            Self::NegativeTimestamp => write!(formatter, "negative observation timestamp"),
            Self::UnknownEvent(event) => write!(formatter, "unknown observation event: {event}"),
            Self::WrongProducer { event, producer } => {
                write!(formatter, "producer {producer} cannot emit {event}")
            }
            Self::ForbiddenField(field) => {
                write!(formatter, "forbidden observation field: {field}")
            }
            Self::InvalidData(detail) => write!(formatter, "invalid observation data: {detail}"),
        }
    }
}

impl std::error::Error for BenchViolation {}

/// Validate one JSON record against the manifest and return its typed form.
pub fn validate_record(value: &Value) -> Result<BenchRecord, BenchViolation> {
    let object = value
        .as_object()
        .ok_or(BenchViolation::InvalidEnvelope("record is not an object"))?;
    const HEADER: &[&str] = &[
        "v", "run", "producer", "lifetime", "seq", "ts", "event", "data",
    ];
    if object.len() != HEADER.len() || !HEADER.iter().all(|key| object.contains_key(*key)) {
        return Err(BenchViolation::InvalidEnvelope(
            "header must contain exactly v, run, producer, lifetime, seq, ts, event, data",
        ));
    }
    let v = object
        .get("v")
        .and_then(Value::as_u64)
        .ok_or(BenchViolation::InvalidEnvelope("v is not an integer"))?;
    if v != SCHEMA_VERSION {
        return Err(BenchViolation::InvalidEnvelope(
            "unsupported schema version",
        ));
    }
    let run = object
        .get("run")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(BenchViolation::InvalidEnvelope("run is missing"))?;
    let lifetime = object
        .get("lifetime")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(BenchViolation::InvalidEnvelope("lifetime is missing"))?;
    let producer = object
        .get("producer")
        .and_then(Value::as_str)
        .and_then(Producer::parse)
        .ok_or(BenchViolation::InvalidEnvelope(
            "producer is not a manifest role",
        ))?;
    let seq = object
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or(BenchViolation::InvalidEnvelope(
            "seq is not an unsigned integer",
        ))?;
    let ts = match object.get("ts") {
        Some(Value::Number(number)) if number.as_i64().is_some_and(|value| value < 0) => {
            return Err(BenchViolation::NegativeTimestamp)
        }
        Some(Value::Number(number)) => number
            .as_u64()
            .ok_or(BenchViolation::InvalidEnvelope("ts is not an integer"))?,
        _ => return Err(BenchViolation::InvalidEnvelope("ts is not an integer")),
    };
    let event_name = object
        .get("event")
        .and_then(Value::as_str)
        .ok_or(BenchViolation::InvalidEnvelope("event is missing"))?;
    let event_spec = event_spec(event_name)
        .ok_or_else(|| BenchViolation::UnknownEvent(event_name.to_owned()))?;
    if !event_spec.contains(&producer) {
        return Err(BenchViolation::WrongProducer {
            event: event_name.to_owned(),
            producer: producer.as_str().to_owned(),
        });
    }
    let data = object
        .get("data")
        .and_then(Value::as_object)
        .ok_or(BenchViolation::InvalidEnvelope("data is not an object"))?;
    for key in data.keys() {
        if FORBIDDEN_FIELDS.contains(&key.as_str()) {
            return Err(BenchViolation::ForbiddenField(key.clone()));
        }
    }
    let mut wire = Map::new();
    wire.insert("event".to_owned(), Value::String(event_name.to_owned()));
    wire.insert("data".to_owned(), Value::Object(data.clone()));
    let event: BenchEvent = serde_json::from_value(Value::Object(wire))
        .map_err(|error| BenchViolation::InvalidData(error.to_string()))?;
    if event.name() != event_name {
        return Err(BenchViolation::InvalidData(
            "event name and data shape disagree".into(),
        ));
    }
    // Serde ignores unknown struct fields by default. Compare the accepted
    // typed data back to the input so an unlisted field cannot ride through,
    // including a forbidden content field.
    let typed = serde_json::to_value(&event)
        .map_err(|_| BenchViolation::InvalidData("typed event encoding".into()))?;
    let typed_data = typed
        .get("data")
        .and_then(Value::as_object)
        .ok_or(BenchViolation::InvalidData("typed event data".into()))?;
    for key in data.keys() {
        if !typed_data.contains_key(key) {
            return Err(BenchViolation::InvalidData(format!(
                "unknown field `{key}`"
            )));
        }
    }
    let record = BenchRecord {
        v,
        run: run.to_owned(),
        producer,
        lifetime: lifetime.to_owned(),
        seq,
        ts,
        event,
    };
    record.validate()?;
    Ok(record)
}

/// Check the baked contract against the checked-in manifest. The adapter tests
/// use it so a schema change cannot silently leave Rust behind.
pub fn validate_manifest(manifest: &Value) -> Result<(), BenchViolation> {
    if manifest.get("schema").and_then(Value::as_u64) != Some(SCHEMA_VERSION) {
        return Err(BenchViolation::InvalidEnvelope("manifest schema"));
    }
    if manifest.get("name").and_then(Value::as_str) != Some(MANIFEST_NAME) {
        return Err(BenchViolation::InvalidEnvelope("manifest name"));
    }
    let producers = manifest
        .get("producers")
        .and_then(Value::as_array)
        .ok_or(BenchViolation::InvalidEnvelope("manifest producers"))?;
    let manifest_producers: Vec<&str> = producers
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    for producer in [
        Producer::Fixture,
        Producer::Dsh,
        Producer::Host,
        Producer::Core,
        Producer::Cli,
        Producer::Access,
    ] {
        if !manifest_producers.contains(&producer.as_str()) {
            return Err(BenchViolation::InvalidEnvelope("manifest producer role"));
        }
    }
    let events = manifest
        .get("events")
        .and_then(Value::as_object)
        .ok_or(BenchViolation::InvalidEnvelope("manifest events"))?;
    if events.len() != EVENT_NAMES.len() {
        return Err(BenchViolation::InvalidEnvelope(
            "manifest event count differs from the Rust adapter",
        ));
    }
    for name in EVENT_NAMES {
        let entry = events
            .get(*name)
            .ok_or(BenchViolation::UnknownEvent((*name).to_owned()))?;
        let expected = event_spec(name).expect("event spec");
        let listed = entry
            .get("producers")
            .and_then(Value::as_array)
            .ok_or(BenchViolation::InvalidEnvelope("event producers"))?;
        let listed: Vec<&str> = listed.iter().filter_map(Value::as_str).collect();
        if listed.len() != expected.len()
            || expected
                .iter()
                .any(|producer| !listed.contains(&producer.as_str()))
        {
            return Err(BenchViolation::WrongProducer {
                event: (*name).to_owned(),
                producer: "manifest".into(),
            });
        }
        if entry
            .get("fields")
            .and_then(Value::as_object)
            .is_none_or(Map::is_empty)
        {
            return Err(BenchViolation::InvalidEnvelope("event fields"));
        }
    }
    let forbidden = manifest
        .get("forbidden_fields")
        .and_then(Value::as_array)
        .ok_or(BenchViolation::InvalidEnvelope("forbidden fields"))?;
    let forbidden: Vec<&str> = forbidden.iter().filter_map(Value::as_str).collect();
    if forbidden.len() != FORBIDDEN_FIELDS.len()
        || FORBIDDEN_FIELDS
            .iter()
            .any(|field| !forbidden.contains(field))
    {
        return Err(BenchViolation::InvalidEnvelope("forbidden field policy"));
    }
    Ok(())
}

/// Validate every sample vector: all `valid` records are accepted and all
/// `invalid` records are rejected.
pub fn validate_vectors(vectors: &Value) -> Result<(), BenchViolation> {
    let valid = vectors
        .get("valid")
        .and_then(Value::as_array)
        .ok_or(BenchViolation::InvalidEnvelope("valid vectors"))?;
    let invalid = vectors
        .get("invalid")
        .and_then(Value::as_array)
        .ok_or(BenchViolation::InvalidEnvelope("invalid vectors"))?;
    for vector in valid {
        validate_record(vector)?;
    }
    for vector in invalid {
        let value = vector.get("value").unwrap_or(vector);
        if validate_record(value).is_ok() {
            return Err(BenchViolation::InvalidEnvelope(
                "an invalid sample vector was accepted",
            ));
        }
    }
    Ok(())
}

/// Every event name in the manifest. Kept in sync by `validate_manifest`.
pub const EVENT_NAMES: &[&str] = &[
    "fixture_clock_check",
    "fixture_slot",
    "fixture_socket_sample",
    "fixture_observe",
    "fixture_emit",
    "fixture_recovery",
    "dsh_callback",
    "dsh_handoff",
    "host_enqueue",
    "host_coalesce",
    "host_dequeue",
    "host_publish",
    "host_command",
    "host_subscribe",
    "core_receipt",
    "core_enqueue",
    "core_dequeue",
    "core_delivery",
    "core_join",
    "core_sync",
    "core_command",
    "cli_write",
    "cli_request",
    "access_query",
    "access_command",
    "access_relay",
    "access_notice",
    "access_transport",
];

pub(super) fn event_spec(name: &str) -> Option<&'static [Producer]> {
    use Producer::*;
    Some(match name {
        "fixture_clock_check"
        | "fixture_slot"
        | "fixture_socket_sample"
        | "fixture_observe"
        | "fixture_emit"
        | "fixture_recovery" => &[Fixture],
        "dsh_callback" | "dsh_handoff" => &[Dsh],
        "host_enqueue" | "host_coalesce" | "host_dequeue" | "host_publish" | "host_command"
        | "host_subscribe" => &[Host],
        "core_receipt" | "core_enqueue" | "core_dequeue" | "core_delivery" | "core_join"
        | "core_sync" | "core_command" => &[Core],
        "cli_write" => &[Core, Cli],
        "cli_request" => &[Cli],
        "access_query" | "access_command" | "access_relay" | "access_notice"
        | "access_transport" => &[Access],
        _ => return None,
    })
}
