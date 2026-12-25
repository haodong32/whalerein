//! Benchmark-only observation of the Host's outbound WebSocket queue.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use hmac::{Hmac, Mac};
use prost::Message;
use rustix::time::{clock_gettime, ClockId};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::Sha256;
use whalerein_proto::{live_frame, session_update, EventEnvelope, EventPayload};

use super::router::Outbound;

const MAX_RECORDS: usize = 8192;
const DRAIN_BATCH: usize = 256;

pub fn monotonic_ns() -> u64 {
    let time = clock_gettime(ClockId::Monotonic);
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

pub struct Preview {
    stream: String,
    block: String,
    batch: String,
    first: u64,
    last: u64,
}

#[derive(Serialize)]
struct Record {
    event: &'static str,
    ts: u64,
    data: Value,
}

#[derive(Default)]
struct Records {
    entries: VecDeque<Record>,
    dropped: u64,
}

pub(super) struct Capture {
    key: zeroize::Zeroizing<[u8; 32]>,
    records: Mutex<Records>,
}

impl Capture {
    pub(super) fn new(key: [u8; 32]) -> Self {
        Self {
            key: zeroize::Zeroizing::new(key),
            records: Mutex::default(),
        }
    }

    fn token(&self, domain: &str, value: &str) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(self.key.as_ref()).expect("HMAC accepts any key");
        mac.update(b"whalerein/latency-token/v1\0");
        mac.update(domain.as_bytes());
        mac.update(&[0]);
        mac.update(value.as_bytes());
        hex::encode(&mac.finalize().into_bytes()[..16])
    }

    pub(super) fn preview(&self, payload: &EventPayload) -> Option<Preview> {
        let session_update::Payload::Live(live) = payload.update.as_ref()?.payload.as_ref()? else {
            return None;
        };
        let attempt = &live.attempt.as_ref()?.attempt_id;
        if !attempt.starts_with("benchmark-slot-")
            || !matches!(live.payload, Some(live_frame::Payload::Delta(_)))
            || live.block_id.is_empty()
        {
            return None;
        }
        Some(Preview {
            stream: self.token("stream", attempt),
            block: self.token("block", &live.block_id),
            batch: self.token(
                "batch",
                &format!("{attempt}:{}:{}", live.first_seq, live.last_seq),
            ),
            first: live.first_seq,
            last: live.last_seq,
        })
    }

    fn record(&self, event: &'static str, ts: u64, data: Value) {
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if records.entries.len() >= MAX_RECORDS {
            records.dropped += 1;
            return;
        }
        records.entries.push_back(Record { event, ts, data });
    }

    pub(super) fn drain(&self) -> Value {
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let length = records.entries.len().min(DRAIN_BATCH);
        let events: Vec<_> = records.entries.drain(..length).collect();
        json!({ "events": events, "dropped": std::mem::take(&mut records.dropped) })
    }
}

#[derive(Default)]
struct QueueState {
    entries: VecDeque<QueueEntry>,
    bytes: usize,
}

struct QueueEntry {
    bytes: usize,
    preview: Option<Publication>,
}

pub(super) struct Queue {
    pub(super) capture: Arc<Capture>,
    state: Mutex<QueueState>,
}

impl Queue {
    pub(super) fn new(capture: Arc<Capture>) -> Self {
        Self {
            capture,
            state: Mutex::default(),
        }
    }

    // Use the same FIFO as the WebSocket receiver. Holding the accounting lock
    // across admission prevents a fast consumer from preceding the enqueue.
    pub(super) fn admission<'a>(&'a self, outbound: &mut Outbound) -> Admission<'a> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let (bytes, preview) = match outbound {
            Outbound::SessionAlert { signal } => (signal.encoded_len(), None),
            Outbound::Event { envelope, .. } => (envelope.encoded_len(), None),
            Outbound::Live {
                envelope, preview, ..
            } => (
                envelope.encoded_len(),
                preview.take().map(|preview| {
                    (
                        self.capture.token("request", &frame_identity(envelope)),
                        preview,
                    )
                }),
            ),
        };
        let preview = preview.map(|(request, preview)| Publication {
            capture: self.capture.clone(),
            request,
            enqueued_at: monotonic_ns(),
            preview,
        });
        Admission {
            state,
            entry: QueueEntry { bytes, preview },
        }
    }

    pub(super) fn dequeue(&self) -> Option<Publication> {
        let timestamp = monotonic_ns();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let entry = state.entries.pop_front()?;
        state.bytes -= entry.bytes;
        let publication = entry.preview?;
        let mut data = publication.queue_data(entry.bytes);
        data["wait_ns"] = json!(timestamp.saturating_sub(publication.enqueued_at));
        self.capture.record("host_dequeue", timestamp, data);
        Some(publication)
    }
}

fn frame_identity(envelope: &EventEnvelope) -> String {
    // A live event has no command ID. Use its real encrypted envelope
    // identity for the contract's opaque publication correlation field.
    format!("{}:{}", envelope.channel_id, hex::encode(&envelope.nonce))
}

pub(super) struct Admission<'a> {
    state: MutexGuard<'a, QueueState>,
    entry: QueueEntry,
}

impl Admission<'_> {
    pub(super) fn accepted(mut self) {
        self.state.bytes += self.entry.bytes;
        if let Some(publication) = &self.entry.preview {
            let mut data = publication.queue_data(self.entry.bytes);
            data["queue_depth"] = json!(self.state.entries.len() + 1);
            data["queue_bytes"] = json!(self.state.bytes);
            publication
                .capture
                .record("host_enqueue", publication.enqueued_at, data);
        }
        self.state.entries.push_back(self.entry);
    }
}

pub(super) struct Publication {
    capture: Arc<Capture>,
    request: String,
    enqueued_at: u64,
    preview: Preview,
}

impl Publication {
    fn queue_data(&self, bytes: usize) -> Value {
        json!({
            "stream": self.preview.stream,
            "block": self.preview.block,
            "batch": self.preview.batch,
            "seq_start": self.preview.first,
            "seq_end": self.preview.last,
            "bytes": bytes,
        })
    }

    pub(super) fn published(self, bytes: usize, accepted: bool) {
        self.capture.record(
            "host_publish",
            monotonic_ns(),
            json!({
                "request": self.request, "attempt": 1, "kind": "event",
                "bytes": bytes, "outcome": if accepted { "accepted" } else { "dropped" },
                "stream": self.preview.stream, "batch": self.preview.batch,
                "seq_start": self.preview.first, "seq_end": self.preview.last,
            }),
        );
    }
}
