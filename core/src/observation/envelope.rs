//! Validate, open and apply transport event envelopes.

use super::*;

/// Enforce the delivery-class payload contract after decryption. Control may
/// carry committed history, state, question and reset updates; only the live
/// class may carry a `LiveFrame`. The two classes never fall back to each
/// other, so a crossed payload is a stable security/protocol failure.
fn enforce_delivery_class(
    class: DeliveryClass,
    update: &whalerein_proto::SessionUpdate,
) -> CoreResult<()> {
    let live = matches!(update.payload, Some(session_update::Payload::Live(_)));
    match (class, live) {
        (DeliveryClass::Control, true) => Err(CoreError::Security(
            "live preview received on the control event topic".into(),
        )),
        (DeliveryClass::Live, false) => Err(CoreError::Security(
            "control payload received on the live topic".into(),
        )),
        _ => Ok(()),
    }
}

/// Resolve, decrypt and apply one received envelope through the class contract.
pub(super) struct Handling {
    pub(super) flow: Flow,
    pub(super) disposition: DequeueDisposition,
    pub(super) reason: Option<&'static str>,
    /// A conversation update actually reached the observation stream.
    pub(super) delivered: bool,
}

fn emit_receipt(
    core: &Core,
    frame: &str,
    bytes: u64,
    decode: crate::observation::bench::Decode,
    scope: Option<String>,
    range: Option<&FrameRange>,
    reason: Option<&'static str>,
) {
    emit_receipt_fact(
        core.diagnostics.bench(),
        frame,
        bytes,
        decode,
        scope,
        range,
        reason,
    );
}

/// Emit one receipt fact against an explicit process outlet. Split from
/// [`emit_receipt`] so a test can observe the boundary without a live `Core`.
pub(super) fn emit_receipt_fact(
    bench: &BenchContext,
    frame: &str,
    bytes: u64,
    decode: crate::observation::bench::Decode,
    scope: Option<String>,
    range: Option<&FrameRange>,
    reason: Option<&'static str>,
) {
    if !bench.enabled() {
        return;
    }
    bench.emit(BenchEvent::CoreReceipt {
        frame: frame.to_owned(),
        kind: crate::observation::bench::ReceiptKind::Event,
        bytes,
        decode,
        scope,
        stream: range.map(|range| range.stream.clone()),
        batch: range.map(|range| range.batch.clone()),
        block: range.and_then(|range| range.block.clone()),
        seq_start: range.map(|range| range.seq_start),
        seq_end: range.map(|range| range.seq_end),
        reason: reason.map(str::to_owned),
    });
}

fn emit_dequeue(
    core: &Core,
    frame: &str,
    wait_ns: u64,
    disposition: DequeueDisposition,
    reason: Option<&'static str>,
) {
    let bench = core.diagnostics.bench();
    if !bench.enabled() {
        return;
    }
    bench.emit(BenchEvent::CoreDequeue {
        frame: frame.to_owned(),
        wait_ns,
        disposition,
        reason: reason.map(str::to_owned),
        // The queue entry is a sealed envelope; dequeue stays frame-joined and
        // never guesses the increment a decoded frame may later name.
        stream: None,
        block: None,
        seq_start: None,
        seq_end: None,
        batch: None,
    });
}

pub(super) fn frame_fact(core: &Core, envelope: &EventEnvelope, enqueued_ns: u64) -> (String, u64) {
    let bench = core.diagnostics.bench();
    if !bench.enabled() {
        return (String::new(), 0);
    }
    let frame = bench.token(
        TokenDomain::Frame,
        &crate::observation::bench::event_frame_identity(envelope),
    );
    let wait_ns = if enqueued_ns == 0 {
        // The enqueue boundary was not observed; never invent residence time.
        0
    } else {
        bench.now_ns().saturating_sub(enqueued_ns)
    };
    (frame, wait_ns)
}

pub(super) fn emit_join_at(
    core: &Core,
    watch_id: &str,
    connection_id: &str,
    generation: u64,
    milestone: JoinMilestone,
    ts: u64,
) {
    let bench = core.diagnostics.bench();
    if !bench.enabled() {
        return;
    }
    bench.emit_at(
        BenchEvent::CoreJoin {
            watch: bench.token(TokenDomain::Watch, watch_id),
            connection: bench.token(TokenDomain::Connection, connection_id),
            generation,
            milestone,
        },
        ts,
    );
}

pub(super) fn emit_join(
    core: &Core,
    watch_id: &str,
    connection_id: &str,
    generation: u64,
    milestone: JoinMilestone,
) {
    let ts = core.diagnostics.bench().now_ns();
    emit_join_at(core, watch_id, connection_id, generation, milestone, ts);
}

fn scope_token(core: &Core, update: &whalerein_proto::SessionUpdate) -> Option<String> {
    update.session.as_ref().map(|session| {
        core.diagnostics.bench().token(
            TokenDomain::Session,
            &format!("{}:{}", session.host_id, session.session_id),
        )
    })
}

/// Resolve, decrypt and apply one received envelope through the class contract.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_envelope(
    core: &Core,
    key: &SessionKey,
    observation_id: &str,
    generation: u64,
    interests: ObservationInterests,
    wire_key: &whalerein_proto::SessionKey,
    watch_id: &str,
    class: DeliveryClass,
    epoch: &str,
    channel: &crate::security::SecureChannel,
    state_revision: &mut u64,
    projection: &mut String,
    conversation: &mut Conversation,
    approvals: &mut ApprovalCache,
    events: &mpsc::Sender<SessionEvent>,
    questions: Option<&watch::Sender<Option<QuestionSignal>>>,
    sync: Option<&crate::sync::SyncService>,
    paged: Option<&mut PagedHistory>,
    byte_budget: usize,
    envelope: &EventEnvelope,
    frame: &str,
    wait_ns: u64,
) -> CoreResult<Handling> {
    let bytes = envelope.encoded_len() as u64;
    // The control and live topics are shared by this Device's connections.
    // Only the observation that owns the Noise channel can open the event.
    if envelope.device_id == channel.device_id()
        && envelope.host_id == channel.host_id()
        && !envelope.channel_id.is_empty()
        && envelope.channel_id != channel.channel_id()
    {
        emit_receipt(
            core,
            frame,
            bytes,
            crate::observation::bench::Decode::Rejected,
            None,
            None,
            Some("channel_replaced"),
        );
        emit_dequeue(
            core,
            frame,
            wait_ns,
            DequeueDisposition::Stale,
            Some("channel_replaced"),
        );
        return Ok(Handling {
            flow: Flow::Continue,
            disposition: DequeueDisposition::Stale,
            reason: Some("channel_replaced"),
            delivered: false,
        });
    }
    // Resolve and verify a referenced control event before opening it.
    let envelope = match core.resolve_event_envelope(envelope, class).await {
        Ok(envelope) => envelope,
        Err(error) => {
            emit_receipt(
                core,
                frame,
                bytes,
                crate::observation::bench::Decode::Rejected,
                None,
                None,
                Some(error.code()),
            );
            emit_dequeue(
                core,
                frame,
                wait_ns,
                DequeueDisposition::Rejected,
                Some(error.code()),
            );
            return Err(error);
        }
    };
    let update = match crate::sync::open_event(channel, &envelope) {
        Ok(crate::sync::OpenedEvent::Update(update)) => {
            let range = FrameRange::from_update(core.diagnostics.bench().as_ref(), &update);
            emit_receipt(
                core,
                frame,
                bytes,
                crate::observation::bench::Decode::Ok,
                scope_token(core, &update),
                range.as_ref(),
                None,
            );
            update
        }
        Ok(crate::sync::OpenedEvent::Closed(closed)) => {
            emit_receipt(
                core,
                frame,
                bytes,
                crate::observation::bench::Decode::Ok,
                None,
                None,
                None,
            );
            // A terminal close is control intent; it is never a live preview.
            if class != DeliveryClass::Control {
                emit_dequeue(
                    core,
                    frame,
                    wait_ns,
                    DequeueDisposition::Rejected,
                    Some("live_close"),
                );
                return Err(CoreError::Security(
                    "control payload received on the live topic".into(),
                ));
            }
            if closed.watch_id == watch_id && closed.session.as_ref() == Some(wire_key) {
                // A Host-authored terminal close is authoritative, like an
                // Access authority reason: never reconnect.
                emit_dequeue(
                    core,
                    frame,
                    wait_ns,
                    DequeueDisposition::Rejected,
                    Some("watch_closed"),
                );
                return Err(CoreError::AuthorityClosed(closed.reason));
            }
            emit_dequeue(
                core,
                frame,
                wait_ns,
                DequeueDisposition::Stale,
                Some("other_watch"),
            );
            return Ok(Handling {
                flow: Flow::Continue,
                disposition: DequeueDisposition::Stale,
                reason: Some("other_watch"),
                delivered: false,
            });
        }
        Err(error) => {
            emit_receipt(
                core,
                frame,
                bytes,
                crate::observation::bench::Decode::Rejected,
                None,
                None,
                Some(error.code()),
            );
            emit_dequeue(
                core,
                frame,
                wait_ns,
                DequeueDisposition::Rejected,
                Some(error.code()),
            );
            return Err(error);
        }
    };
    if let Err(error) = enforce_delivery_class(class, &update) {
        emit_dequeue(
            core,
            frame,
            wait_ns,
            DequeueDisposition::Rejected,
            Some(error.code()),
        );
        return Err(error);
    }
    if update.session.as_ref() != Some(wire_key) || update.watch_id != watch_id {
        emit_dequeue(
            core,
            frame,
            wait_ns,
            DequeueDisposition::Stale,
            Some("scope_mismatch"),
        );
        return Ok(Handling {
            flow: Flow::Continue,
            disposition: DequeueDisposition::Stale,
            reason: Some("scope_mismatch"),
            delivered: false,
        });
    }
    let Some(payload) = update.payload else {
        let error = CoreError::Security("empty typed update".into());
        emit_dequeue(
            core,
            frame,
            wait_ns,
            DequeueDisposition::Rejected,
            Some(error.code()),
        );
        return Err(error);
    };
    let handling = match handle_update(
        core,
        key,
        observation_id,
        generation,
        interests,
        wire_key,
        epoch,
        state_revision,
        projection,
        conversation,
        approvals,
        events,
        questions,
        sync,
        paged,
        byte_budget,
        payload,
        frame,
    )
    .await
    {
        Ok(handling) => handling,
        Err(error) => {
            emit_dequeue(
                core,
                frame,
                wait_ns,
                DequeueDisposition::Rejected,
                Some(error.code()),
            );
            return Err(error);
        }
    };
    emit_dequeue(core, frame, wait_ns, handling.disposition, handling.reason);
    Ok(handling)
}

#[allow(clippy::too_many_arguments)]
async fn handle_update(
    core: &Core,
    key: &SessionKey,
    observation_id: &str,
    generation: u64,
    interests: ObservationInterests,
    wire_key: &whalerein_proto::SessionKey,
    epoch: &str,
    state_revision: &mut u64,
    projection: &mut String,
    conversation: &mut Conversation,
    approvals: &mut ApprovalCache,
    events: &mpsc::Sender<SessionEvent>,
    questions: Option<&watch::Sender<Option<QuestionSignal>>>,
    sync: Option<&crate::sync::SyncService>,
    paged: Option<&mut PagedHistory>,
    byte_budget: usize,
    payload: session_update::Payload,
    frame: &str,
) -> CoreResult<Handling> {
    let bench = core.diagnostics.bench();
    match payload {
        session_update::Payload::Questions(descriptor) => {
            if interests.questions {
                signal_descriptor(questions, descriptor);
            }
            Ok(Handling {
                flow: Flow::Continue,
                disposition: DequeueDisposition::Applied,
                reason: None,
                delivered: false,
            })
        }
        session_update::Payload::Live(frame_payload) => {
            if !interests.conversation {
                return Ok(Handling {
                    flow: Flow::Continue,
                    disposition: DequeueDisposition::Applied,
                    reason: None,
                    delivered: false,
                });
            }
            let range = FrameRange::from_frame(bench.as_ref(), &frame_payload);
            let (view, live) = conversation.live_decided(&frame_payload)?;
            let disposition = match live {
                LiveDisposition::Applied => DequeueDisposition::Applied,
                LiveDisposition::Duplicate => DequeueDisposition::Duplicate,
                LiveDisposition::Stale => DequeueDisposition::Stale,
            };
            let Some(view) = view else {
                return Ok(Handling {
                    flow: Flow::Continue,
                    disposition,
                    reason: None,
                    delivered: false,
                });
            };
            let (sent, _) = send_conversation(
                bench.as_ref(),
                events,
                key,
                observation_id,
                generation,
                view,
                frame,
                range.as_ref(),
            )
            .await;
            Ok(Handling {
                flow: if sent { Flow::Continue } else { Flow::Done },
                disposition,
                reason: None,
                delivered: sent,
            })
        }
        session_update::Payload::History(batch) => {
            if !interests.conversation {
                return Ok(Handling {
                    flow: Flow::Continue,
                    disposition: DequeueDisposition::Applied,
                    reason: None,
                    delivered: false,
                });
            }
            if let Some(paged) = paged {
                if batch.projection_id != *projection {
                    return Ok(Handling {
                        flow: Flow::Reconnect,
                        disposition: DequeueDisposition::Stale,
                        reason: Some("projection_changed"),
                        delivered: false,
                    });
                }
                let mut sink = paged_sink(core, events, key, observation_id, generation);
                let contiguous = paged
                    .receive(core, conversation, batch, byte_budget, &mut sink)
                    .await?;
                return Ok(if sink.failed {
                    Handling {
                        flow: Flow::Done,
                        disposition: DequeueDisposition::Rejected,
                        reason: None,
                        delivered: false,
                    }
                } else if contiguous {
                    Handling {
                        flow: Flow::Continue,
                        disposition: DequeueDisposition::Applied,
                        reason: None,
                        delivered: true,
                    }
                } else {
                    Handling {
                        flow: Flow::Reconnect,
                        disposition: DequeueDisposition::Applied,
                        reason: None,
                        delivered: false,
                    }
                });
            }
            let Some(sync) = sync else {
                return Err(CoreError::Internal(
                    "conversation sync is unavailable".into(),
                ));
            };
            if batch.projection_id.is_empty() || batch.projection_id != *projection {
                conversation.reset_projection("");
                *projection = batch.projection_id.clone();
                return Ok(Handling {
                    flow: Flow::Reconnect,
                    disposition: DequeueDisposition::Stale,
                    reason: Some("projection_changed"),
                    delivered: false,
                });
            }
            let outcome = sync.apply_batch(key, &batch)?;
            let mut delivered = false;
            match outcome {
                BatchOutcome::Applied => {
                    for change in &batch.changes {
                        let Some(view) = conversation.committed_once(change)? else {
                            continue;
                        };
                        let (sent, _) = send_conversation(
                            bench.as_ref(),
                            events,
                            key,
                            observation_id,
                            generation,
                            view,
                            frame,
                            None,
                        )
                        .await;
                        if !sent {
                            return Ok(Handling {
                                flow: Flow::Done,
                                disposition: DequeueDisposition::Applied,
                                reason: None,
                                delivered: true,
                            });
                        }
                        delivered = true;
                        for activity in conversation.take_activity_updates() {
                            if !send_event(
                                events,
                                key,
                                observation_id,
                                generation,
                                SessionEventPayload::Conversation(activity),
                            )
                            .await
                            {
                                return Ok(Handling {
                                    flow: Flow::Done,
                                    disposition: DequeueDisposition::Applied,
                                    reason: None,
                                    delivered: true,
                                });
                            }
                        }
                    }
                    Ok(Handling {
                        flow: Flow::Continue,
                        disposition: DequeueDisposition::Applied,
                        reason: None,
                        delivered,
                    })
                }
                BatchOutcome::Duplicate => Ok(Handling {
                    flow: Flow::Continue,
                    disposition: DequeueDisposition::Duplicate,
                    reason: None,
                    delivered: false,
                }),
                BatchOutcome::Gap => {
                    let mut sink = EventSink {
                        bench: bench.clone(),
                        frame: frame.to_owned(),
                        events,
                        key,
                        observation_id,
                        generation,
                        failed: false,
                    };
                    core.sync_conversation(key, conversation, true, false, projection, &mut sink)
                        .await?;
                    if sink.failed {
                        return Ok(Handling {
                            flow: Flow::Done,
                            disposition: DequeueDisposition::WaitingGap,
                            reason: Some("history_gap"),
                            delivered: false,
                        });
                    }
                    Ok(Handling {
                        flow: Flow::Continue,
                        disposition: DequeueDisposition::WaitingGap,
                        reason: Some("history_gap"),
                        delivered: false,
                    })
                }
            }
        }
        session_update::Payload::State(state) => {
            if state.session.as_ref() != Some(wire_key) {
                return Err(CoreError::Security("state update scope mismatch".into()));
            }
            if interests.questions {
                if let Some(descriptor) = state.questions.clone() {
                    signal_descriptor(questions, descriptor);
                }
            }
            if !interests.conversation {
                return Ok(Handling {
                    flow: Flow::Continue,
                    disposition: DequeueDisposition::Applied,
                    reason: None,
                    delivered: false,
                });
            }
            if state.projection_id.is_empty() || state.projection_id != *projection {
                if paged.is_none() {
                    conversation.reset_projection("");
                }
                *projection = state.projection_id.clone();
                return Ok(Handling {
                    flow: Flow::Reconnect,
                    disposition: DequeueDisposition::Stale,
                    reason: Some("projection_changed"),
                    delivered: false,
                });
            }
            if state.live_epoch != epoch {
                return Ok(Handling {
                    flow: Flow::Reconnect,
                    disposition: DequeueDisposition::Stale,
                    reason: Some("epoch_changed"),
                    delivered: false,
                });
            }
            if state.revision > *state_revision {
                *state_revision = state.revision;
                // A state event carries transition markers; approvals are
                // merged from their bounded query so they stay current without
                // riding the event. A transiently failed read keeps the last
                // emitted approvals and marks them stale so the next lease
                // tick retries instead of visibly erasing a pending approval.
                let mut next: crate::conversation::SessionState = state.into();
                match fetch_approvals(core, key).await {
                    Some(fresh) => {
                        approvals.items = fresh;
                        approvals.stale = false;
                    }
                    None => approvals.stale = true,
                }
                next.approvals = approvals.items.clone();
                if !send_event(
                    events,
                    key,
                    observation_id,
                    generation,
                    SessionEventPayload::Conversation(ViewUpdate::State(next)),
                )
                .await
                {
                    return Ok(Handling {
                        flow: Flow::Done,
                        disposition: DequeueDisposition::Applied,
                        reason: None,
                        delivered: false,
                    });
                }
                return Ok(Handling {
                    flow: Flow::Continue,
                    disposition: DequeueDisposition::Applied,
                    reason: None,
                    delivered: false,
                });
            }
            Ok(Handling {
                flow: Flow::Continue,
                disposition: DequeueDisposition::Duplicate,
                reason: None,
                delivered: false,
            })
        }
        session_update::Payload::Reset(_) => {
            if !interests.conversation {
                return Ok(Handling {
                    flow: Flow::Continue,
                    disposition: DequeueDisposition::Applied,
                    reason: None,
                    delivered: false,
                });
            }
            if let Some(paged) = paged {
                paged.invalidate();
            } else {
                conversation.reset(epoch);
                core.sync_service()?.discard_stage(key)?;
            }
            Ok(Handling {
                flow: Flow::Reconnect,
                disposition: DequeueDisposition::Applied,
                reason: None,
                delivered: false,
            })
        }
    }
}

pub(super) enum Flow {
    Continue,
    Done,
    Reconnect,
}
