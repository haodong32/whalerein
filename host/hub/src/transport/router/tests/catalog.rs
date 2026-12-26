//! Best-effort `HostCatalogChanged` broadcast: capability gating, channel
//! coverage and restart-safe version ordering.

use super::super::{Outbound, OverflowSignal};
use super::*;

/// Decrypt one Host event with the device receive key.
fn decrypt_event(
    h2c: &[u8; 32],
    envelope: &whalerein_proto::EventEnvelope,
) -> whalerein_proto::EventPayload {
    use chacha20poly1305::aead::{Aead, Payload as AeadPayload};
    use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
    use prost::Message as _;

    let aad = crate::transport::crypto::event_aad(&crate::transport::crypto::EventAad {
        host_id: "host-1",
        device_id: &envelope.device_id,
        channel_id: &envelope.channel_id,
        created_at_unix_ms: envelope.created_at_unix_ms,
    });
    let cipher = ChaCha20Poly1305::new_from_slice(h2c).unwrap();
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&envelope.nonce),
            AeadPayload {
                msg: &envelope.ciphertext,
                aad: &aad,
            },
        )
        .unwrap();
    whalerein_proto::EventPayload::decode(plaintext.as_slice()).unwrap()
}

fn receive_key(device: &Device) -> [u8; 32] {
    device
        .keys
        .as_ref()
        .expect("established channel keys")
        .split_for_test()
        .1
}

/// Collect catalog envelopes arriving within one broadcast window.
async fn collect_catalog(
    receiver: &mut tokio::sync::mpsc::Receiver<super::super::Outbound>,
    window: Duration,
) -> Vec<whalerein_proto::EventEnvelope> {
    let mut frames = Vec::new();
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let wait = (deadline - now).min(Duration::from_millis(50));
        if let Ok(Some(outbound)) = tokio::time::timeout(wait, receiver.recv()).await {
            let envelope = take_envelope(outbound);
            // The explicit envelope marker is the only catalog selector;
            // trace_id is diagnostic and is never inspected for routing.
            if envelope.catalog_changed {
                frames.push(envelope);
            }
        }
    }
    frames
}

/// Drain a pending coalesced broadcast so the next assertion observes only the
/// action it just performed.
async fn flush_catalog(
    receiver: &mut tokio::sync::mpsc::Receiver<super::super::Outbound>,
) -> Vec<whalerein_proto::EventEnvelope> {
    collect_catalog(receiver, Duration::from_millis(450)).await
}

fn capable_device(hub: &Hub, id: &str, channel_id: &str) -> Device {
    let mut device = Device::new();
    device.id = id.into();
    device.channel_id = channel_id.into();
    device.catalog_changed_events = true;
    device.grant_id = hub
        .admit_cloud_paired(&DeviceId::parse(device.id.clone()).unwrap(), &device.public)
        .unwrap()
        .grant_id;
    device
}

#[tokio::test]
async fn catalog_change_reaches_capable_channels_only() {
    let (hub, router, mut legacy, mut published) = fixture_with_outbox().await;
    let _adapter = attach_shared(&hub, "reg-a").await;
    let instance = hub.owner_catalog().expect("owner catalog")[0]
        .public_id
        .clone();
    establish(&router, &mut legacy).await;

    // A second Device that advertised `ChannelHello.catalog_changed_events`.
    let mut capable = capable_device(&hub, "fixture-laptop", "fixture-laptop-channel");
    establish(&router, &mut capable).await;

    // Flush any broadcast queued by the attach that preceded the channels.
    let early = flush_catalog(&mut published).await;
    assert!(
        early.iter().all(|envelope| envelope.device_id != legacy.id),
        "a legacy client must never receive a catalog frame: {early:?}"
    );

    hub.mark_offline(&instance).expect("mark offline");
    let frames = collect_catalog(&mut published, Duration::from_millis(800)).await;
    assert!(
        !frames.is_empty(),
        "the catalog-capable channel must receive the invalidation"
    );
    assert!(
        frames
            .iter()
            .all(|envelope| envelope.device_id == capable.id
                && envelope.channel_id == capable.channel_id),
        "only catalog-capable channels may receive HostCatalogChanged, got {frames:?}"
    );
    let payload = decrypt_event(&receive_key(&capable), &frames[0]);
    assert!(payload.update.is_none());
    let changed = payload.catalog_changed.expect("catalog payload variant");
    assert!(changed.version > 0, "version must advance");
    assert!(
        frames.iter().all(|envelope| envelope.catalog_changed),
        "every catalog invalidation must carry the explicit marker: {frames:?}"
    );
    assert!(
        frames.iter().all(|envelope| envelope.trace_id == "catalog"),
        "Hosts keep the stable diagnostic trace for pre-marker clients: {frames:?}"
    );
}

#[tokio::test]
async fn catalog_change_reaches_every_capable_channel_for_one_device() {
    let (hub, router, mut phone, mut published) = fixture_with_outbox().await;
    let _adapter = attach_shared(&hub, "reg-a").await;
    let instance = hub.owner_catalog().expect("owner catalog")[0]
        .public_id
        .clone();
    phone.catalog_changed_events = true;
    establish(&router, &mut phone).await;

    // Keep the first channel non-idle with a live watch so a second channel for
    // the same Device coexists, as a command and an observation connection do.
    let session = only_session(&router, &mut phone).await;
    let _watch = open_watch(&router, &mut phone, "catalog-watch", &session).await;
    let first_channel = phone.channel_id.clone();
    let first_key = receive_key(&phone);
    reconnect(&router, &mut phone, "phone-catalog-channel-2").await;
    let second_channel = phone.channel_id.clone();

    let early = flush_catalog(&mut published).await;
    assert!(
        early
            .iter()
            .all(|envelope| envelope.channel_id != first_channel),
        "pre-mutation flush must include no stale first-channel frame"
    );

    hub.mark_offline(&instance).expect("mark offline");
    let frames = collect_catalog(&mut published, Duration::from_millis(800)).await;
    let mut channels: Vec<&str> = frames
        .iter()
        .map(|envelope| envelope.channel_id.as_str())
        .collect();
    channels.sort_unstable();
    channels.dedup();
    assert_eq!(
        channels,
        vec![first_channel.as_str(), second_channel.as_str()],
        "every capable channel of the Device must receive the invalidation, got {frames:?}"
    );

    let first = frames
        .iter()
        .find(|envelope| envelope.channel_id == first_channel)
        .expect("first channel frame");
    let second = frames
        .iter()
        .find(|envelope| envelope.channel_id == second_channel)
        .expect("second channel frame");
    assert!(decrypt_event(&first_key, first).catalog_changed.is_some());
    assert!(decrypt_event(&receive_key(&phone), second)
        .catalog_changed
        .is_some());
}

#[tokio::test]
async fn catalog_version_advances_across_a_host_router_restart() {
    let (hub, router, _device, mut published) = fixture_with_outbox().await;
    let _adapter = attach_shared(&hub, "reg-a").await;
    let instance = hub.owner_catalog().expect("owner catalog")[0]
        .public_id
        .clone();
    let mut capable = capable_device(&hub, "fixture-phone", "fixture-phone-channel");
    establish(&router, &mut capable).await;

    // Stand in for an older Host process that started well before this one.
    let older_seed = u64::try_from(crate::util::now_unix_ms()).unwrap() - 10_000;
    router.catalog_version.store(older_seed, Ordering::SeqCst);
    let _ = flush_catalog(&mut published).await;

    hub.mark_offline(&instance).expect("mark offline");
    let before = collect_catalog(&mut published, Duration::from_millis(800)).await;
    let before_version = before
        .last()
        .map(|envelope| decrypt_event(&receive_key(&capable), envelope))
        .and_then(|payload| payload.catalog_changed)
        .expect("pre-restart catalog version")
        .version;
    assert!(before_version > older_seed);

    // A restarted Host uses the same durable Host identity against the same
    // hub state; its first broadcast must sort after the previous process's.
    let restarted = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let (outbox, mut restarted_published) = tokio::sync::mpsc::channel(64);
    restarted.set_outbox(outbox, Arc::new(OverflowSignal::new()));
    let mut restarted_device = capable_device(&hub, "fixture-laptop", "fixture-laptop-channel");
    establish(&restarted, &mut restarted_device).await;
    // Let the restarted broadcaster subscribe before the next invalidation.
    tokio::time::sleep(Duration::from_millis(100)).await;
    flush_restarted(&mut restarted_published).await;

    hub.mark_offline(&instance).expect("mark offline again");
    let after = collect_catalog(&mut restarted_published, Duration::from_millis(800)).await;
    let after_version = after
        .last()
        .map(|envelope| decrypt_event(&receive_key(&restarted_device), envelope))
        .and_then(|payload| payload.catalog_changed)
        .expect("post-restart catalog version")
        .version;
    assert!(
        after_version > before_version,
        "restarted Host version {after_version} must exceed previous last {before_version}"
    );
}

#[tokio::test]
async fn a_full_outbox_catalog_hint_requests_a_reconnect_instead_of_dropping() {
    let (hub, router, mut capable, mut published) = fixture_with_outbox().await;
    let _adapter = attach_shared(&hub, "reg-a").await;
    let instance = hub.owner_catalog().expect("owner catalog")[0]
        .public_id
        .clone();
    capable.catalog_changed_events = true;
    establish(&router, &mut capable).await;
    // Let the attach broadcast settle before swapping in a full outbox, so the
    // assertion observes only the invalidation triggered below.
    let _ = flush_catalog(&mut published).await;

    let (filler_tx, mut filler_rx) = tokio::sync::mpsc::channel(1);
    filler_tx
        .try_send(Outbound::Event {
            device_id: "filler".into(),
            envelope: whalerein_proto::EventEnvelope::default(),
        })
        .expect("prefill the one-slot outbox");
    let overflow = Arc::new(OverflowSignal::new());
    router.set_outbox(filler_tx, Arc::clone(&overflow));
    let notified = overflow.notified();
    hub.mark_offline(&instance).expect("mark offline");
    tokio::time::timeout(Duration::from_secs(2), notified)
        .await
        .expect("a full outbox must request a reconnect instead of dropping the catalog hint");
    assert!(
        matches!(
            filler_rx.try_recv(),
            Ok(Outbound::Event { device_id, .. }) if device_id == "filler"
        ),
        "the full outbox keeps its existing frame; the catalog hint must not evict it"
    );
    assert!(
        filler_rx.try_recv().is_err(),
        "the catalog hint must not be queued into the full outbox"
    );
}

async fn flush_restarted(receiver: &mut tokio::sync::mpsc::Receiver<super::super::Outbound>) {
    let _ = collect_catalog(receiver, Duration::from_millis(250)).await;
}
