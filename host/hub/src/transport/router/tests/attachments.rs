//! Attachment transport, cache and object lifecycle.

use super::*;

#[tokio::test]
async fn attachment_open_stages_one_encrypted_object() {
    use crate::synthetic::{session as synthetic_session, SyntheticAdapter, SyntheticInstanceSpec};
    use crate::StoreKind;
    use tokio::io::AsyncWriteExt;

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let device_id = DeviceId::parse(PHONE).unwrap();
    hub.admit_cloud_device(
        &device_id,
        crate::PublicKeyRef::from_public_key(b"phone"),
        Rights::FULL,
    )
    .unwrap();
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "A",
        "fp-a",
        StoreKind::Isolated,
    )
    .with_send()
    .with_session(synthetic_session("native-1", "One", true, true, None))
    .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec())]));
    hub.register_adapter(adapter.clone()).unwrap();
    let instance = hub
        .attach_candidate("synthetic", &adapter.candidate("reg-a").unwrap())
        .await
        .unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    let session_id = hub
        .sessions(&device_id, &instance.public_id)
        .unwrap()
        .sessions[0]
        .session_id
        .as_str()
        .to_string();
    let router = HostRouter::new(hub, "host-1", HostIdentity::generate());
    let scope = router
        .attachment_scope(
            device_id.as_str(),
            Some(&crate::PublicSessionId::from_hex(&session_id).unwrap()),
            Some(instance.public_id.as_str()),
        )
        .unwrap();
    let handle = router.seal_attachment(
        &scope,
        &crate::NativeAttachmentRef {
            attachment_id: "att-1".into(),
            media_type: "text/plain".into(),
            width: None,
            height: None,
            bytes: None,
            name: None,
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..4 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream)
                .await
                .expect("complete request");
            requests.push(String::from_utf8_lossy(&request).into_owned());
            let response = match index {
                0 => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":5,"expiresAtUnixMs":"99"}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                1 | 3 => {
                    "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                }
                _ => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    router.set_access(crate::transport::access::AccessClient::new(format!(
        "http://{address}"
    )));
    let response = router
        .attachment_open(
            &device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: session_id.clone(),
                }),
                attachment_ref: handle.clone(),
            },
        )
        .await
        .unwrap();
    let Some(response_payload::Payload::OpenAttachmentResult(result)) = response.payload else {
        panic!("open")
    };
    let object = result.attachment.unwrap().object.unwrap();
    assert_eq!(object.plaintext_bytes, 5);
    assert_eq!(object.key.len(), 32);
    // The native bridge frame budget is 256 KiB, so one pull stays at 128 KiB.
    assert!(adapter.max_pull_bytes("reg-a") > 0);
    assert!(adapter.max_pull_bytes("reg-a") <= 128 * 1024);
    let cached = router
        .attachment_open(
            &device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: session_id.clone(),
                }),
                attachment_ref: handle,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        cached.payload,
        Some(response_payload::Payload::OpenAttachmentResult(_))
    ));
    assert_eq!(server.await.unwrap().len(), 4);
}

#[test]
fn attachment_aad_is_domain_separated() {
    assert_eq!(
        super::super::attachment_aad(&[1, 2], 7),
        b"whalerein/attachment/v4|0102|7".to_vec()
    );
    assert_eq!(super::super::sha256_bytes(b"x").len(), 32);
}

#[test]
fn attachment_ttl_defaults_to_thirty_minutes_and_is_env_overridable() {
    assert_eq!(super::super::ATTACHMENT_OBJECT_TTL_MS, 30 * 60 * 1000);
    assert_eq!(
        super::super::parse_attachment_ttl(None).unwrap(),
        30 * 60 * 1000
    );
    assert_eq!(
        super::super::parse_attachment_ttl(Some("60000")).unwrap(),
        60_000,
        "an operator override wins"
    );
    assert_eq!(
        super::super::parse_attachment_ttl(Some(" ")).unwrap(),
        super::super::ATTACHMENT_OBJECT_TTL_MS
    );
    assert!(super::super::parse_attachment_ttl(Some("0")).is_err());
    assert!(super::super::parse_attachment_ttl(Some("-1")).is_err());
    assert!(
        super::super::parse_attachment_ttl(Some("1")).is_err(),
        "a one-millisecond lifetime is rejected as absurd"
    );
    assert!(super::super::parse_attachment_ttl(Some("1000")).is_err());
    assert!(super::super::parse_attachment_ttl(Some("not-a-number")).is_err());
    assert!(super::super::parse_attachment_ttl(Some("999999999999")).is_err());
    assert_eq!(
        super::super::parse_attachment_max_bytes(None).unwrap(),
        16 * 1024 * 1024 - 16 * 20
    );
    assert_eq!(
        super::super::parse_attachment_max_bytes(Some("1024")).unwrap(),
        1024
    );
    assert!(super::super::parse_attachment_max_bytes(Some("0")).is_err());
    assert!(super::super::parse_attachment_max_bytes(Some("-1")).is_err());
    assert!(super::super::parse_attachment_max_bytes(Some("x")).is_err());
    assert_eq!(
        super::super::attachment_min_remaining_ms(super::super::ATTACHMENT_OBJECT_TTL_MS),
        5 * 60 * 1000,
        "the default margin is five minutes"
    );
    assert_eq!(
        super::super::attachment_min_remaining_ms(1_000),
        999,
        "the margin never swallows the whole lifetime"
    );
}

#[test]
fn attachment_policy_keeps_chunks_within_the_object() {
    for size in [0u64, 1, 5, 128 * 1024, 8 * 1024 * 1024, 9 * 1024 * 1024] {
        let policy = super::super::attachment_policy(size);
        assert_eq!(policy.max_total_bytes, size.max(1));
        assert!(policy.max_chunk_bytes >= 1);
        assert!(policy.max_chunk_bytes as u64 <= policy.max_total_bytes);
        assert_eq!(
            policy.max_chunk_bytes,
            size.clamp(1, 8 * 1024 * 1024) as u32
        );
    }
    assert_eq!(super::super::attachment_policy(5).max_chunk_bytes, 5);
    assert_eq!(
        super::super::attachment_policy(64 * 1024 * 1024).max_chunk_bytes,
        8 * 1024 * 1024
    );
}

struct AttachmentFixture {
    dir: tempfile::TempDir,
    hub: Arc<Hub>,
    router: HostRouter,
    identity: HostIdentity,
    device_id: DeviceId,
    session_id: String,
    instance: String,
    handle: String,
    adapter: Arc<SyntheticAdapter>,
}

impl AttachmentFixture {
    fn database(&self) -> std::path::PathBuf {
        self.dir.path().join("hub").join("hub-state.sqlite")
    }

    async fn open(
        &self,
    ) -> Result<whalerein_proto::AttachmentMetadata, (whalerein_proto::ErrorCode, String)> {
        open_attachment_metadata(
            &self.router,
            &self.device_id,
            &self.session_id,
            &self.handle,
        )
        .await
    }

    /// Mint a fresh sealed handle for the same native attachment, as a fresh
    /// history read does.
    fn reseal(&self, bytes: Option<u64>) -> String {
        let scope = self
            .router
            .attachment_scope(
                self.device_id.as_str(),
                Some(&crate::PublicSessionId::from_hex(&self.session_id).unwrap()),
                None,
            )
            .unwrap();
        self.router.seal_attachment(
            &scope,
            &crate::NativeAttachmentRef {
                attachment_id: "att-1".into(),
                media_type: "text/plain".into(),
                width: None,
                height: None,
                bytes,
                name: None,
            },
        )
    }
}

async fn attachment_fixture() -> AttachmentFixture {
    attachment_fixture_with_media("text/plain").await
}

async fn attachment_fixture_with_media(media_type: &str) -> AttachmentFixture {
    attachment_fixture_with_store(crate::StoreKind::Isolated, true, None, false, media_type).await
}

async fn attachment_fixture_with_store(
    store: crate::StoreKind,
    scope_proved: bool,
    scope_store: Option<&str>,
    consent: bool,
    media_type: &str,
) -> AttachmentFixture {
    attachment_fixture_full(
        store,
        scope_proved,
        scope_store,
        consent,
        media_type,
        None,
        false,
    )
    .await
}

async fn attachment_fixture_full(
    store: crate::StoreKind,
    scope_proved: bool,
    scope_store: Option<&str>,
    consent: bool,
    media_type: &str,
    declared_size: Option<u64>,
    pull_error: bool,
) -> AttachmentFixture {
    attachment_fixture_custom(
        store,
        scope_proved,
        scope_store,
        consent,
        media_type,
        declared_size,
        pull_error,
        |spec| spec,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn attachment_fixture_custom(
    store: crate::StoreKind,
    scope_proved: bool,
    scope_store: Option<&str>,
    consent: bool,
    media_type: &str,
    declared_size: Option<u64>,
    pull_error: bool,
    customize: impl FnOnce(
        crate::synthetic::SyntheticInstanceSpec,
    ) -> crate::synthetic::SyntheticInstanceSpec,
) -> AttachmentFixture {
    use crate::synthetic::{session as synthetic_session, SyntheticAdapter, SyntheticInstanceSpec};

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let device_id = DeviceId::parse(PHONE).unwrap();
    hub.admit_cloud_device(
        &device_id,
        crate::PublicKeyRef::from_public_key(b"phone"),
        Rights::FULL,
    )
    .unwrap();
    let spec = SyntheticInstanceSpec::new("reg-a", "A", "fp-a", store)
        .with_send()
        .with_session(synthetic_session(
            "native-1",
            "One",
            scope_proved,
            true,
            scope_store,
        ));
    let spec = if pull_error {
        spec.with_attachment_pull_error("att-1", media_type, "note.txt", b"hello".to_vec())
    } else {
        match declared_size {
            Some(declared) => spec.with_attachment_declared_size(
                "att-1",
                media_type,
                "note.txt",
                b"hello".to_vec(),
                declared,
            ),
            None => spec.with_attachment("att-1", media_type, "note.txt", b"hello".to_vec()),
        }
    };
    let spec = customize(spec);
    let adapter = Arc::new(SyntheticAdapter::new(vec![spec]));
    hub.register_adapter(adapter.clone()).unwrap();
    let instance = hub
        .attach_candidate("synthetic", &adapter.candidate("reg-a").unwrap())
        .await
        .unwrap();
    if consent {
        hub.set_store_consent(scope_store.expect("consent store"), true)
            .unwrap();
    }
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    let session_id = hub
        .sessions(&device_id, &instance.public_id)
        .unwrap()
        .sessions[0]
        .session_id
        .as_str()
        .to_string();
    let identity = HostIdentity::generate();
    let router = HostRouter::new(hub.clone(), "host-1", identity.clone());
    let scope = router
        .attachment_scope(
            device_id.as_str(),
            Some(&crate::PublicSessionId::from_hex(&session_id).unwrap()),
            Some(instance.public_id.as_str()),
        )
        .unwrap();
    let handle = router.seal_attachment(
        &scope,
        &crate::NativeAttachmentRef {
            attachment_id: "att-1".into(),
            media_type: "text/plain".into(),
            width: None,
            height: None,
            bytes: None,
            name: None,
        },
    );
    AttachmentFixture {
        dir,
        hub,
        router,
        identity,
        device_id,
        session_id,
        instance: instance.public_id.clone(),
        handle,
        adapter,
    }
}

async fn open_attachment_metadata(
    router: &HostRouter,
    device_id: &DeviceId,
    session_id: &str,
    handle: &str,
) -> Result<whalerein_proto::AttachmentMetadata, (whalerein_proto::ErrorCode, String)> {
    let response = router
        .attachment_open(
            device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: session_id.to_string(),
                }),
                attachment_ref: handle.to_string(),
            },
        )
        .await?;
    let Some(response_payload::Payload::OpenAttachmentResult(result)) = response.payload else {
        panic!("open attachment response is missing")
    };
    result.attachment.ok_or((
        whalerein_proto::ErrorCode::Internal,
        "attachment metadata is missing".into(),
    ))
}

fn attachment_access_response(index: usize) -> String {
    match index % 3 {
        0 => {
            let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":5,"expiresAtUnixMs":"99"}"#;
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        1 => {
            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
        }
        _ => {
            let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        }
    }
}

/// Serve exactly `count` Access requests, routing reserve, upload, finish,
/// verify and delete by method and path. Runs out of requests on purpose so a
/// test can prove an upload did not happen.
async fn serve_fixed_attachment_access(
    count: usize,
) -> (
    crate::transport::access::AccessClient,
    tokio::task::JoinHandle<usize>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..count {
            let (mut stream, _) = listener.accept().await.unwrap();
            let Some(request) = read_http_request(&mut stream).await else {
                break;
            };
            let method = recorded_request_line(&request)
                .split_whitespace()
                .next()
                .unwrap_or_default();
            let path = recorded_request_path(&request);
            let response = if method == "POST" && path == "/v1/relay/objects" {
                let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":5,"expiresAtUnixMs":"99"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else if path.ends_with("/verify") || method == "PUT" {
                "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            } else if path.ends_with("/finish") {
                let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else if method == "DELETE" {
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            };
            if stream.write_all(response.as_bytes()).await.is_err() {
                break;
            }
            let _ = stream.shutdown().await;
        }
        count
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        server,
    )
}

/// Serve exactly `count` Access requests and return every raw request so a
/// test can inspect the signed expiry.
async fn serve_recorded_attachment_access(
    count: usize,
) -> (
    crate::transport::access::AccessClient,
    tokio::task::JoinHandle<Vec<String>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..count {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream)
                .await
                .expect("complete request");
            requests.push(String::from_utf8_lossy(&request).into_owned());
            stream
                .write_all(attachment_access_response(index).as_bytes())
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        server,
    )
}

fn request_body(request: &str) -> &str {
    request
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_default()
}

/// Build one cacheable metadata value without uploading anything. The payload
/// expiry is deliberately independent of the row expiry so a test can prove
/// which one the cache checks.
fn cached_attachment_metadata(
    session: &whalerein_proto::SessionKey,
    expires_at_unix_ms: i64,
    payload_expires_at_unix_ms: i64,
) -> whalerein_proto::AttachmentMetadata {
    whalerein_proto::AttachmentMetadata {
        session: Some(session.clone()),
        attachment_ref: "stale-reference".into(),
        media_type: "text/plain".into(),
        name: "note.txt".into(),
        size: 5,
        policy: Some(super::super::attachment_policy(5)),
        transfer_id: "0123456789abcdef0123456789abcdef".into(),
        expires_at_unix_ms,
        object: Some(whalerein_proto::AttachmentObject {
            object: Some(whalerein_proto::PayloadReference {
                object_id: "0123456789abcdef0123456789abcdef".into(),
                owner_node_id: "access".into(),
                ciphertext_bytes: 32,
                sha256: vec![3; 32],
                expires_at_unix_ms: payload_expires_at_unix_ms,
                purpose: whalerein_proto::PayloadPurpose::AttachmentPart as i32,
            }),
            key: Vec::new(),
            nonce: vec![7; 7],
            plaintext_sha256: vec![8; 32],
            plaintext_bytes: 5,
        }),
    }
}

fn cached_attachment_metadata_with_object(
    session: &whalerein_proto::SessionKey,
    object_id: &str,
    expires_at_unix_ms: i64,
    payload_expires_at_unix_ms: i64,
) -> whalerein_proto::AttachmentMetadata {
    let mut metadata =
        cached_attachment_metadata(session, expires_at_unix_ms, payload_expires_at_unix_ms);
    if let Some(object) = metadata.object.as_mut() {
        if let Some(reference) = object.object.as_mut() {
            reference.object_id = object_id.to_string();
        }
    }
    metadata
}

fn fixture_native(bytes: Option<u64>) -> crate::NativeAttachmentRef {
    crate::NativeAttachmentRef {
        attachment_id: "att-1".into(),
        media_type: "text/plain".into(),
        width: None,
        height: None,
        bytes,
        name: None,
    }
}

/// Serve Access requests until aborted, delaying each reply so concurrent opens
/// overlap. Returns the accepted request count.
async fn serve_counting_attachment_access(
    delay: Duration,
) -> (
    crate::transport::access::AccessClient,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    let accepted = counter.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let index = accepted.fetch_add(1, Ordering::SeqCst);
            if read_http_request(&mut stream).await.is_none() {
                return;
            }
            tokio::time::sleep(delay).await;
            if stream
                .write_all(attachment_access_response(index).as_bytes())
                .await
                .is_err()
            {
                return;
            }
            let _ = stream.shutdown().await;
        }
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        counter,
        server,
    )
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Serve Access requests until aborted, recording every raw request. The
/// recorded PUT body is the exact ciphertext a Device/Core would fetch. The
/// server binds each object to its reserving device like real Access.
async fn serve_recording_attachment_access() -> (
    crate::transport::access::AccessClient,
    Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
) {
    serve_owned_attachment_access(204).await
}

/// The request line of one raw recorded HTTP request.
fn recorded_request_line(request: &[u8]) -> &str {
    let end = find_bytes(request, b"\r\n").unwrap_or(request.len());
    std::str::from_utf8(&request[..end]).unwrap_or_default()
}

fn recorded_request_path(request: &[u8]) -> &str {
    recorded_request_line(request)
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
}

/// One Host-origin request header from a raw HTTP/1.1 request.
fn request_header(request: &[u8], name: &str) -> Option<String> {
    let headers_end = find_bytes(request, b"\r\n\r\n")?;
    let headers = String::from_utf8_lossy(&request[..headers_end]);
    headers.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

/// Device-bound object ownership as real Access enforces it: a reservation
/// belongs to exactly one device and a foreign device gets 403.
#[derive(Default)]
struct FakeObjectOwners {
    owners: std::collections::HashMap<String, String>,
}

impl FakeObjectOwners {
    fn reserve(&mut self, object_id: &str, device_id: &str) {
        self.owners
            .insert(object_id.to_string(), device_id.to_string());
    }

    fn allows(&self, request: &[u8]) -> bool {
        let Some(object_id) = recorded_object_id(request) else {
            return true;
        };
        let Some(owner) = self.owners.get(&object_id) else {
            return true;
        };
        request_header(request, "WhaleRein-Device-Id").as_deref() == Some(owner.as_str())
    }
}

/// Object id named by `/v1/relay/objects/{id}...` or `PUT {id}`.
fn recorded_object_id(request: &[u8]) -> Option<String> {
    let path = recorded_request_path(request);
    let rest = path.strip_prefix("/v1/relay/objects/")?;
    let id = rest.split('/').next()?;
    (!id.is_empty()).then(|| id.to_string())
}

/// Serve Access requests until aborted with device-bound reservations and a
/// unique object id per reserve. Any request that names an object from a
/// different device fails with 403 exactly like real Access.
async fn serve_owned_attachment_access(
    verify_status: u16,
) -> (
    crate::transport::access::AccessClient,
    Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let server = tokio::spawn(async move {
        let mut owners = FakeObjectOwners::default();
        let mut next_object = 0u64;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let Some(request) = read_http_request(&mut stream).await else {
                return;
            };
            recorded.lock().unwrap().push(request.clone());
            let method = recorded_request_line(&request)
                .split_whitespace()
                .next()
                .unwrap_or_default();
            let path = recorded_request_path(&request);
            let is_reserve = method == "POST" && path == "/v1/relay/objects";
            let response = if is_reserve {
                let body: serde_json::Value =
                    serde_json::from_slice(request_body_bytes(&request)).unwrap_or_default();
                let device = body
                    .get("deviceId")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                next_object += 1;
                let object_id = format!("{next_object:032x}");
                owners.reserve(&object_id, &device);
                let body = format!(
                    r#"{{"objectId":"{object_id}","ownerNodeId":"access","uploadPath":"/v1/relay/objects/{object_id}","maxBytes":5,"expiresAtUnixMs":"99"}}"#
                );
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else if !owners.allows(&request) {
                "HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            } else if path.ends_with("/verify") {
                let reason = match verify_status {
                    204 => "No Content",
                    404 => "Not Found",
                    409 => "Conflict",
                    _ => "Internal Server Error",
                };
                format!(
                    "HTTP/1.1 {verify_status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
            } else if method == "PUT" {
                "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            } else if path.ends_with("/finish") {
                let object_id = recorded_object_id(&request).unwrap_or_default();
                let body = format!(r#"{{"objectId":"{object_id}","state":"ready"}}"#);
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else if path == "/v1/relay/attachments/fence" || method == "DELETE" {
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            };
            if stream.write_all(response.as_bytes()).await.is_err() {
                return;
            }
            let _ = stream.shutdown().await;
        }
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        requests,
        server,
    )
}

fn cache_hit_verify_requests(requests: &[Vec<u8>]) -> usize {
    requests
        .iter()
        .filter(|request| recorded_request_path(request).ends_with("/verify"))
        .count()
}

fn fence_requests(requests: &[Vec<u8>]) -> Vec<&Vec<u8>> {
    requests
        .iter()
        .filter(|request| {
            recorded_request_line(request) == "POST /v1/relay/attachments/fence HTTP/1.1"
        })
        .collect()
}

fn delete_requests(requests: &[Vec<u8>]) -> usize {
    requests
        .iter()
        .filter(|request| recorded_request_line(request).starts_with("DELETE "))
        .count()
}

fn reserve_requests(requests: &[Vec<u8>]) -> usize {
    requests
        .iter()
        .filter(|request| recorded_request_line(request) == "POST /v1/relay/objects HTTP/1.1")
        .count()
}

/// Serve attachment Access requests until aborted, answering every verify POST
/// with `verify_status`, every DELETE with success and every reserve POST with
/// a fixed ready object. Also reports reserve, verify and delete counts.
async fn serve_verifying_attachment_access(
    verify_status: u16,
) -> (
    crate::transport::access::AccessClient,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let reserves = Arc::new(AtomicUsize::new(0));
    let verifies = Arc::new(AtomicUsize::new(0));
    let deletes = Arc::new(AtomicUsize::new(0));
    let reserve_counter = reserves.clone();
    let verify_counter = verifies.clone();
    let delete_counter = deletes.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let Some(request) = read_http_request(&mut stream).await else {
                return;
            };
            let method = recorded_request_line(&request)
                .split_whitespace()
                .next()
                .unwrap_or_default();
            let path = recorded_request_path(&request);
            let response = if path.ends_with("/verify") {
                verify_counter.fetch_add(1, Ordering::SeqCst);
                let reason = match verify_status {
                    204 => "No Content",
                    404 => "Not Found",
                    409 => "Conflict",
                    _ => "Internal Server Error",
                };
                format!(
                    "HTTP/1.1 {verify_status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
            } else if path == "/v1/relay/attachments/fence" {
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            } else if method == "DELETE" {
                delete_counter.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            } else if method == "PUT" {
                "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            } else if path.ends_with("/finish") {
                let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                reserve_counter.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":5,"expiresAtUnixMs":"99"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            if stream.write_all(response.as_bytes()).await.is_err() {
                return;
            }
            let _ = stream.shutdown().await;
        }
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        reserves,
        verifies,
        deletes,
        server,
    )
}

/// Decrypt one captured attachment object exactly as Core's `FrameReader` does:
/// STREAM frames keyed by the cached key and nonce, bound to the v4 AAD.
fn decrypt_like_core(metadata: &whalerein_proto::AttachmentMetadata, ciphertext: &[u8]) -> Vec<u8> {
    let object = metadata.object.as_ref().expect("attachment object");
    assert_eq!(object.key.len(), 32, "Core requires a 32-byte key");
    assert_eq!(
        object.nonce.len(),
        7,
        "Core routes 7-byte nonces to FrameReader"
    );
    assert_eq!(object.plaintext_bytes, metadata.size);
    assert_eq!(
        object
            .object
            .as_ref()
            .expect("payload reference")
            .ciphertext_bytes,
        ciphertext.len() as u64
    );
    let key: [u8; 32] = object.key.as_slice().try_into().unwrap();
    let nonce: [u8; 7] = object.nonce.as_slice().try_into().unwrap();
    let aad = super::super::attachment_aad(&nonce, metadata.size);
    let plaintext =
        whalerein_crypto::attachment_stream::decrypt_frames(&key, &nonce, &aad, ciphertext)
            .expect("cached metadata opens the captured object");
    assert_eq!(plaintext.len() as u64, metadata.size);
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(&plaintext);
    assert_eq!(
        hasher.finalize().as_slice(),
        object.plaintext_sha256.as_slice()
    );
    // A different nonce in the AAD is exactly the failure Core reports when the
    // metadata does not belong to the object.
    let mut wrong_nonce = nonce;
    wrong_nonce[0] ^= 1;
    assert!(whalerein_crypto::attachment_stream::decrypt_frames(
        &key,
        &wrong_nonce,
        &super::super::attachment_aad(&wrong_nonce, metadata.size),
        ciphertext,
    )
    .is_err());
    plaintext
}

#[tokio::test]
async fn attachment_cache_hit_survives_a_new_router() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(4).await;
    fixture.router.set_access(access.clone());
    let first = fixture.open().await.unwrap();
    let key = first.object.as_ref().unwrap().key.clone();
    assert_eq!(first.object.as_ref().unwrap().plaintext_bytes, 5);

    // A new router loses every in-memory cache entry; the durable store and the
    // Host identity must still satisfy the second open without an upload.
    let restarted = HostRouter::new(fixture.hub.clone(), "host-1", fixture.identity.clone());
    restarted.set_access(access);
    let second = open_attachment_metadata(
        &restarted,
        &fixture.device_id,
        &fixture.session_id,
        &fixture.handle,
    )
    .await
    .unwrap();
    assert_eq!(second.object.as_ref().unwrap().key, key);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        4
    );
}

#[tokio::test]
/// C1: a real SQLite restart, a new sealed reference and a cache hit.
async fn c1_restart_with_a_new_sealed_reference_hits_the_sqlite_cache_and_decrypts() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_recording_attachment_access().await;
    fixture.router.set_access(access.clone());

    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    // A fresh history read after the restart names the same native occurrence
    // without needing a native open.
    let fresh = fixture.reseal(Some(5));
    assert_ne!(
        fresh, fixture.handle,
        "the restarted open uses a fresh handle"
    );
    let state_dir = fixture.dir.path().join("hub");
    let identity = fixture.identity.clone();
    let device_id = fixture.device_id.clone();
    let session_id = fixture.session_id.clone();

    // A real restart: release the single-writer state lock and open a brand-new
    // Hub on the same SQLite store. Only the durable cache row and the Host
    // identity carry over.
    drop(fixture.router);
    drop(fixture.hub);
    drop(fixture.adapter);
    let hub = Hub::open(HubConfig::new(&state_dir)).unwrap();
    // A real Host restart also reattaches its agent instance. The cache-hit
    // authorization path requires a live registration, so restore one before
    // opening the attachment again.
    use crate::synthetic::{session as synthetic_session, SyntheticAdapter, SyntheticInstanceSpec};
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "A",
        "fp-a",
        crate::StoreKind::Isolated,
    )
    .with_send()
    .with_session(synthetic_session("native-1", "One", true, true, None))
    .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec())]));
    hub.register_adapter(adapter.clone()).unwrap();
    let instance = hub
        .attach_candidate("synthetic", &adapter.candidate("reg-a").unwrap())
        .await
        .unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", identity);
    router.set_access(access);

    let second = open_attachment_metadata(&router, &device_id, &session_id, &fresh)
        .await
        .unwrap();
    assert_eq!(
        second.attachment_ref, fresh,
        "the fresh reference is restamped"
    );
    assert_eq!(second.object.as_ref().unwrap().key, first_key);

    // Exactly the first materialization reached Access: reserve, PUT and
    // finish. The cache hit adds one separate verify POST and no new reserve,
    // PUT or finish.
    let captured = requests.lock().unwrap();
    assert_eq!(
        captured.len(),
        4,
        "a restart must not reserve or upload the object again"
    );
    assert_eq!(reserve_requests(&captured), 1, "one reserve");
    assert_eq!(
        cache_hit_verify_requests(&captured),
        1,
        "the cache hit verifies the payload"
    );
    assert!(
        captured[1].starts_with(b"PUT "),
        "the second recorded request is the ciphertext PUT"
    );
    assert_eq!(
        decrypt_like_core(&second, request_body_bytes(&captured[1])),
        b"hello"
    );
    let object = second.object.as_ref().unwrap();
    let reserve: serde_json::Value =
        serde_json::from_slice(request_body_bytes(&captured[0])).unwrap();
    let plain_hash = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        &object.plaintext_sha256,
    );
    let ciphertext_hash = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        super::super::sha256_bytes(request_body_bytes(&captured[1])),
    );
    assert_eq!(reserve["sha256"], ciphertext_hash);
    assert_ne!(ciphertext_hash, plain_hash);
    for request in captured.iter() {
        let wire = String::from_utf8_lossy(request);
        assert!(!wire.contains(&plain_hash));
        assert!(!wire.contains("note.txt"));
        assert!(!wire.contains("text/plain"));
    }
    drop(captured);

    let connection =
        rusqlite::Connection::open(fixture.dir.path().join("hub/hub-state.sqlite")).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1);
    server.abort();
}

#[tokio::test]
async fn attachment_object_key_is_sealed_in_the_store() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(3).await;
    fixture.router.set_access(access);
    let metadata = fixture.open().await.unwrap();
    let key = metadata.object.as_ref().unwrap().key.clone();
    assert_eq!(key.len(), 32);

    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let (cache_key, stored, sealed): (String, Vec<u8>, Vec<u8>) = connection
        .query_row(
            "SELECT cache_key, metadata, key_sealed FROM attachment_objects",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert!(!contains_bytes(&stored, &key));
    assert!(!contains_bytes(&sealed, &key));
    assert_ne!(sealed, key);
    let opened =
        crate::transport::attachment_object::open_key(&fixture.identity, &cache_key, &sealed)
            .unwrap();
    assert_eq!(opened.to_vec(), key);

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        3
    );
}

#[tokio::test]
async fn expired_attachment_object_is_ignored_and_replaced() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(6).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.unwrap().key;

    // Expire the row deterministically instead of sleeping for the real TTL.
    let (authority, cache_key) = cached_key(&fixture, &fixture_native(None), 5);
    fixture
        .router
        .set_attachment_cache_expiry(&authority, &cache_key, 0);

    let second = fixture.open().await.unwrap();
    let second_key = second.object.unwrap().key;
    assert_ne!(second_key, first_key, "expired object must be re-uploaded");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        6
    );

    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the expired row is deleted before replacement");
}

#[tokio::test]
async fn a_second_device_never_reuses_the_first_devices_cached_object() {
    let fixture = attachment_fixture().await;
    // The fake enforces exactly what real Access enforces: an object belongs to
    // the reserving device and every other device gets 403.
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);

    // Device A materializes its own object.
    let first = fixture.open().await.unwrap();
    let first_object = first
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    let first_key = first.object.as_ref().unwrap().key.clone();

    // Device B is a different grant scope with its own fresh sealed handle for
    // the same native occurrence.
    let tablet = DeviceId::parse("tablet").unwrap();
    fixture
        .hub
        .admit_cloud_device(
            &tablet,
            crate::PublicKeyRef::from_public_key(b"tablet"),
            Rights::FULL,
        )
        .unwrap();
    let session = crate::PublicSessionId::from_hex(&fixture.session_id).unwrap();
    let scope = fixture
        .router
        .attachment_scope(tablet.as_str(), Some(&session), None)
        .unwrap();
    let handle = fixture
        .router
        .seal_attachment(&scope, &fixture_native(Some(5)));
    assert_ne!(handle, fixture.handle, "device B mints its own handle");

    let metadata = open_attachment_metadata(&fixture.router, &tablet, &fixture.session_id, &handle)
        .await
        .unwrap();
    let second_object = metadata
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    assert_ne!(
        second_object, first_object,
        "device B must own a distinct Access object"
    );
    assert_ne!(
        metadata.object.as_ref().unwrap().key,
        first_key,
        "device B re-encrypts its own object"
    );
    assert_eq!(
        metadata.attachment_ref, handle,
        "B's reference is restamped"
    );
    assert_eq!(
        metadata.session.as_ref().unwrap().session_id,
        fixture.session_id
    );
    // Each device performed its own native open and closed exactly once.
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 2);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 2);

    let captured = requests.lock().unwrap();
    assert_eq!(
        captured.len(),
        6,
        "device B reserves, uploads and finishes its own object"
    );
    assert_eq!(reserve_requests(&captured), 2, "one reserve per device");
    assert_eq!(
        cache_hit_verify_requests(&captured),
        0,
        "both opens were misses; no cross-device cache hit verified"
    );
    assert_eq!(
        decrypt_like_core(&metadata, request_body_bytes(&captured[4])),
        b"hello"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_is_rejected_after_the_instance_is_unchecked() {
    let fixture = attachment_fixture().await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();

    fixture
        .hub
        .set_checked(&fixture.instance, false)
        .expect("uncheck");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(code, whalerein_proto::ErrorCode::Conflict),
        "an unchecked instance is a state conflict that asks the client to refresh: {code:?}"
    );
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "the rejected cache hit must not touch the adapter"
    );
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_is_rejected_after_the_session_is_deactivated() {
    let fixture = attachment_fixture().await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    fixture
        .hub
        .store()
        .deactivate_sessions(&authority, &fixture.instance)
        .expect("delete sessions");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Conflict);
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "a deleted session must not reopen a native handle"
    );
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_is_rejected_after_the_session_becomes_stale() {
    let fixture = attachment_fixture().await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();

    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    fixture
        .hub
        .store()
        .mark_sessions_stale(&authority, &fixture.instance)
        .expect("stale");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Conflict);
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_survives_an_unavailable_instance_until_recovery() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    let first_object = first
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();

    // The agent process vanished between heartbeats: the live adapter handle is
    // gone while the instance and its sessions stay stored and non-stale.
    fixture.hub.forget_live_instances_for_test();
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::InstanceUnavailable);

    let rows = fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "a transient outage must not evict the durable cache row"
    );
    assert_eq!(rows[0].object_id, first_object);
    {
        let captured = requests.lock().unwrap();
        assert_eq!(
            delete_requests(&captured),
            0,
            "no Access object may be released for a transient outage"
        );
        assert!(
            fence_requests(&captured).is_empty(),
            "a transient outage must not fence the conversation scope"
        );
        assert_eq!(reserve_requests(&captured), 1);
    }

    // The agent reconnects under the same registration and incarnation.
    fixture
        .hub
        .attach_candidate(
            "synthetic",
            &fixture.adapter.candidate("reg-a").expect("candidate"),
        )
        .await
        .expect("recover");
    let recovered = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &recovered,
    )
    .await
    .unwrap();
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        1,
        "the recovered open is a cache hit, not a new reserve"
    );
    assert_eq!(delete_requests(&captured), 0);
    assert!(fence_requests(&captured).is_empty());
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_survives_a_stale_session_until_recovery() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();

    // An inventory page that did not name this session marks it stale without
    // deleting it. The cached object is still authorized.
    fixture
        .hub
        .store()
        .mark_sessions_stale(&authority, &fixture.instance)
        .expect("stale");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Conflict);

    let rows = fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "a stale session must not evict the durable cache row"
    );
    {
        let captured = requests.lock().unwrap();
        assert_eq!(delete_requests(&captured), 0);
        assert!(
            fence_requests(&captured).is_empty(),
            "a stale session must not fence the conversation scope"
        );
        assert_eq!(reserve_requests(&captured), 1);
    }

    // A complete inventory page names the session again and clears staleness.
    fixture
        .hub
        .refresh_inventory(&fixture.instance)
        .await
        .expect("refresh inventory");
    let recovered = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &recovered,
    )
    .await
    .unwrap();
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        1,
        "the recovered open is a cache hit, not a new reserve"
    );
    assert_eq!(delete_requests(&captured), 0);
    assert!(fence_requests(&captured).is_empty());
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn revoking_device_a_keeps_device_bs_cached_object_reusable() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);

    // Device A materializes its own object.
    let a_metadata = fixture.open().await.unwrap();
    let a_object = a_metadata
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();

    // Device B is a second grant scope with its own object in the same
    // conversation.
    let tablet = DeviceId::parse("tablet").unwrap();
    fixture
        .hub
        .admit_cloud_device(
            &tablet,
            crate::PublicKeyRef::from_public_key(b"tablet"),
            Rights::FULL,
        )
        .unwrap();
    let session = crate::PublicSessionId::from_hex(&fixture.session_id).unwrap();
    let scope = fixture
        .router
        .attachment_scope(tablet.as_str(), Some(&session), None)
        .unwrap();
    let b_handle = fixture
        .router
        .seal_attachment(&scope, &fixture_native(Some(5)));
    let b_metadata =
        open_attachment_metadata(&fixture.router, &tablet, &fixture.session_id, &b_handle)
            .await
            .unwrap();
    let b_key = b_metadata.object.as_ref().unwrap().key.clone();
    let b_object = b_metadata
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    assert_ne!(a_object, b_object);
    assert_eq!(reserve_requests(&requests.lock().unwrap()), 2);

    // Revoke A exactly like the owner revocation path: the grant dies first,
    // then A's objects are released.
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let grant = fixture
        .hub
        .store()
        .active_grant_for_device(&authority, fixture.device_id.as_str())
        .unwrap()
        .expect("device A grant");
    assert!(fixture
        .hub
        .revoke_grant(&grant.grant_id, "test revocation")
        .unwrap());
    let removed = fixture
        .router
        .delete_device_attachments(fixture.device_id.as_str())
        .await;
    assert_eq!(removed, 1);

    {
        let captured = requests.lock().unwrap();
        assert_eq!(
            delete_requests(&captured),
            1,
            "only the revoked device's Access object is released"
        );
        assert!(
            fence_requests(&captured).is_empty(),
            "device revocation must not fence the shared conversation scope"
        );
        assert_eq!(reserve_requests(&captured), 2);
    }

    // Only A's row is gone; B's object is untouched.
    let rows = fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].device_id, tablet.as_str());
    assert_eq!(rows[0].object_id, b_object);

    // A is denied.
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fixture.handle,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(code, whalerein_proto::ErrorCode::Forbidden),
        "the revoked device is denied: {code:?}"
    );
    let a_handle = fixture.reseal(Some(5));
    assert!(
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &a_handle
        )
        .await
        .is_err(),
        "the revoked device stays denied even with a fresh handle"
    );

    // B still reads its cached object without a new reserve.
    let b_again =
        open_attachment_metadata(&fixture.router, &tablet, &fixture.session_id, &b_handle)
            .await
            .unwrap();
    assert_eq!(b_again.object.as_ref().unwrap().key, b_key);
    assert_eq!(
        b_again
            .object
            .as_ref()
            .unwrap()
            .object
            .as_ref()
            .unwrap()
            .object_id,
        b_object
    );
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        2,
        "device B reuses its own cached object"
    );
    assert_eq!(delete_requests(&captured), 1);
    assert!(fence_requests(&captured).is_empty());
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_is_rejected_after_shared_store_consent_is_revoked() {
    let fixture = attachment_fixture_with_store(
        crate::StoreKind::Shared {
            store_id: "store-1".into(),
            opt_in: false,
        },
        false,
        Some("store-1"),
        true,
        "text/plain",
    )
    .await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    assert_eq!(first.size, 5);

    fixture
        .hub
        .set_store_consent("store-1", false)
        .expect("revoke consent");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Forbidden);
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "the cached object must not be served after consent is withdrawn"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(
        delete_requests(&captured),
        1,
        "the cached object is released"
    );
    assert_eq!(
        fence_requests(&captured).len(),
        1,
        "lost consent fences the conversation scope"
    );
    drop(captured);
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    assert!(fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap()
        .is_empty());
    server.abort();
}

#[tokio::test]
async fn attachment_metrics_track_hits_misses_verify_and_flights() {
    let fixture = attachment_fixture().await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let fresh = fixture.reseal(Some(5));
    open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    let text = fixture.router.metrics_snapshot();
    assert!(
        text.contains("whalerein_hub_attachment_cache_hits_total 1"),
        "{text}"
    );
    assert!(
        text.contains("whalerein_hub_attachment_cache_misses_total 1"),
        "{text}"
    );
    assert!(
        text.contains("whalerein_hub_attachment_verify_total{result=\"found\"} 1"),
        "{text}"
    );
    assert!(
        text.contains("whalerein_hub_attachment_flights 0"),
        "{text}"
    );
    server.abort();
}

#[tokio::test]
async fn a_cancelled_attachment_open_releases_its_flight_and_gauge() {
    let fixture = attachment_fixture().await;
    let (access, _counter, server) =
        serve_counting_attachment_access(Duration::from_millis(200)).await;
    fixture.router.set_access(access);
    // Cancel the caller while the upload is still in flight. The abandoned
    // future must not leave a permanent flight entry or a stuck gauge.
    let cancelled = tokio::time::timeout(Duration::from_millis(50), fixture.open()).await;
    assert!(
        cancelled.is_err(),
        "the open must still be in flight when the caller is cancelled"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let text = fixture.router.metrics_snapshot();
        if text.contains("whalerein_hub_attachment_flights 0") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "a cancelled open must release its flight gauge:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while fixture.adapter.attachment_close_count("reg-a") == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a cancelled open must still close the native handle it opened"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 1);
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    server.abort();
}

#[tokio::test]
async fn repeated_cache_hits_do_not_reverify_within_the_positive_ttl() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();

    for _ in 0..3 {
        let fresh = fixture.reseal(Some(5));
        let metadata = open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fresh,
        )
        .await
        .unwrap();
        assert_eq!(metadata.object.as_ref().unwrap().key, first_key);
    }
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        1,
        "only the first open uploads"
    );
    assert_eq!(
        cache_hit_verify_requests(&captured),
        1,
        "repeated cache hits reuse one verify result inside the TTL"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_negative_verify_result_is_not_retried_immediately() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(404).await;
    fixture.router.set_access(access);
    let now = crate::util::now_unix_ms();
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    // Two device-scoped rows name the same dead Access object. The first open
    // caches the 404 negatively; the second must not hit Access verify again.
    let object_id = "0123456789abcdef0123456789abcdef";
    for device in ["phone", "tablet"] {
        let native = fixture_native(Some(5));
        let key = super::super::attachment_cache_key(
            &fixture.router.host_id,
            &authority,
            &fixture.instance,
            &fixture.session_id,
            device,
            &native,
            5,
        );
        fixture.router.persist_attachment_object(
            &authority,
            &key,
            device,
            &fixture.session_id,
            &cached_attachment_metadata_with_object(
                &session,
                object_id,
                now + 10 * 60 * 1000,
                now + 10 * 60 * 1000,
            ),
            &[7u8; 32],
            now + 10 * 60 * 1000,
        );
    }

    let tablet = DeviceId::parse("tablet").unwrap();
    fixture
        .hub
        .admit_cloud_device(
            &tablet,
            crate::PublicKeyRef::from_public_key(b"tablet"),
            Rights::FULL,
        )
        .unwrap();
    let tablet_session = crate::PublicSessionId::from_hex(&fixture.session_id).unwrap();
    let tablet_scope = fixture
        .router
        .attachment_scope(tablet.as_str(), Some(&tablet_session), None)
        .unwrap();
    let tablet_handle = fixture
        .router
        .seal_attachment(&tablet_scope, &fixture_native(Some(5)));

    let first = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fixture.reseal(Some(5)),
    )
    .await
    .unwrap();
    assert!(first.object.is_some());
    let second = open_attachment_metadata(
        &fixture.router,
        &tablet,
        &fixture.session_id,
        &tablet_handle,
    )
    .await
    .unwrap();
    assert!(second.object.is_some());
    let captured = requests.lock().unwrap();
    assert_eq!(
        cache_hit_verify_requests(&captured),
        1,
        "a fresh negative result suppresses the immediate second verify"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_stale_verify_cannot_delete_a_newer_cache_row() {
    let fixture = attachment_fixture().await;
    let now = crate::util::now_unix_ms();
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let key = super::super::attachment_cache_key(
        &fixture.router.host_id,
        &authority,
        &fixture.instance,
        &fixture.session_id,
        fixture.device_id.as_str(),
        &fixture_native(Some(5)),
        5,
    );
    let old_object = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let new_object = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    fixture.router.persist_attachment_object(
        &authority,
        &key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &cached_attachment_metadata_with_object(
            &session,
            old_object,
            now + 10 * 60 * 1000,
            now + 10 * 60 * 1000,
        ),
        &[1u8; 32],
        now + 10 * 60 * 1000,
    );
    fixture.router.persist_attachment_object(
        &authority,
        &key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &cached_attachment_metadata_with_object(
            &session,
            new_object,
            now + 10 * 60 * 1000,
            now + 10 * 60 * 1000,
        ),
        &[2u8; 32],
        now + 10 * 60 * 1000,
    );

    assert!(
        !fixture
            .router
            .invalidate_attachment_cache_at(&authority, &key, Some(old_object)),
        "a stale generation must not match a newer row"
    );
    let row = fixture
        .hub
        .store()
        .attachment_object(&authority, &key, now)
        .unwrap()
        .expect("the fresh row survives");
    assert_eq!(row.object_id, new_object);
    assert!(fixture
        .router
        .invalidate_attachment_cache_at(&authority, &key, Some(new_object)));
    assert!(fixture
        .hub
        .store()
        .attachment_object(&authority, &key, now)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_cache_row_inside_the_safety_margin_is_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    let (authority, cache_key) = cached_key(&fixture, &fixture_native(None), 5);
    let now = crate::util::now_unix_ms();
    // Two minutes of lifetime is below the five-minute safety margin.
    fixture
        .router
        .set_attachment_cache_expiry(&authority, &cache_key, now + 2 * 60 * 1000);

    let second = fixture.open().await.unwrap();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "a nearly expired object is re-materialized instead of served"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 2);
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn maintenance_purges_expired_cache_rows_with_an_injected_clock() {
    let fixture = attachment_fixture().await;
    let now = crate::util::now_unix_ms();
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let key = super::super::attachment_cache_key(
        &fixture.router.host_id,
        &authority,
        &fixture.instance,
        &fixture.session_id,
        fixture.device_id.as_str(),
        &fixture_native(Some(5)),
        5,
    );
    fixture.router.persist_attachment_object(
        &authority,
        &key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &cached_attachment_metadata(&session, now + 1_000, now + 1_000),
        &[3u8; 32],
        now + 1_000,
    );
    assert_eq!(
        fixture
            .hub
            .store()
            .count_attachment_objects(&authority, now)
            .unwrap(),
        1
    );
    fixture
        .router
        .run_attachment_maintenance_at(now + 2_000)
        .await;
    assert_eq!(
        fixture
            .hub
            .store()
            .count_attachment_objects(&authority, now + 2_000)
            .unwrap(),
        0,
        "periodic maintenance removes rows that expired without a lookup"
    );
}

#[tokio::test]
async fn media_types_are_normalized_before_upload_and_on_cache_hits() {
    for (source, expected) in [
        ("", "application/octet-stream"),
        ("image/png; charset=binary", "image/png"),
        ("  IMAGE/PNG  ", "image/png"),
        ("image/照片", "application/octet-stream"),
    ] {
        let fixture = attachment_fixture_with_media(source).await;
        let (access, _requests, server) = serve_owned_attachment_access(204).await;
        fixture.router.set_access(access);
        let first = fixture.open().await.unwrap();
        assert_eq!(first.media_type, expected, "source {source:?}");
        let fresh = fixture.reseal(Some(5));
        let second = open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fresh,
        )
        .await
        .unwrap();
        assert_eq!(second.media_type, expected, "cache hit for {source:?}");
        server.abort();
    }
}

#[tokio::test]
async fn a_declared_size_mismatch_is_rejected_and_never_cached() {
    let fixture = attachment_fixture_full(
        crate::StoreKind::Isolated,
        true,
        None,
        false,
        "text/plain",
        Some(99),
        false,
    )
    .await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::PayloadDigestMismatch);
    assert!(detail.contains("size"), "{detail}");
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        0,
        "a mismatch must not upload the object"
    );
    drop(captured);
    assert_eq!(
        open_attachments_in(&fixture),
        0,
        "the native handle is closed"
    );
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0);
    server.abort();
}

#[tokio::test]
async fn an_unknown_declared_size_uses_the_actual_spooled_bytes() {
    let fixture = attachment_fixture_full(
        crate::StoreKind::Isolated,
        true,
        None,
        false,
        "text/plain",
        Some(0),
        false,
    )
    .await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let metadata = fixture.open().await.unwrap();
    assert_eq!(metadata.size, 5);
    let object = metadata.object.as_ref().unwrap();
    assert_eq!(object.plaintext_bytes, 5);
    assert_eq!(object.plaintext_sha256.len(), 32);
    server.abort();
}

#[tokio::test]
async fn an_attachment_over_the_local_size_limit_is_rejected_before_spooling() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.router.set_attachment_max_bytes_for_test(4);
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::PayloadTooLarge);
    assert!(detail.contains("size limit"), "{detail}");
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 0);
    drop(captured);
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        rows, 0,
        "an over-limit attachment never creates a cache row"
    );
    server.abort();
}

#[tokio::test]
async fn an_oversized_sealed_reference_is_rejected_before_unsealing() {
    let fixture = attachment_fixture().await;
    let (code, detail) = fixture
        .router
        .attachment_open(
            &fixture.device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: fixture.session_id.clone(),
                }),
                attachment_ref: "x".repeat(2049),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::InvalidArgument);
    assert!(detail.contains("too large"), "{detail}");
}

#[tokio::test]
async fn a_tampered_object_id_cannot_reuse_the_cached_metadata() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    {
        let connection = rusqlite::Connection::open(fixture.database()).unwrap();
        connection
            .execute(
                "UPDATE attachment_objects SET object_id = 'ffffffffffffffffffffffffffffffff'",
                [],
            )
            .unwrap();
    }
    let second = fixture.open().await.unwrap();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "a tampered row is evicted and re-materialized"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 2);
    assert_eq!(delete_requests(&captured), 1);
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn attachment_reserve_carries_the_conversation_scope() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let captured = requests.lock().unwrap();
    let reserve = captured
        .iter()
        .find(|request| recorded_request_line(request) == "POST /v1/relay/objects HTTP/1.1")
        .expect("one reserve");
    let body: serde_json::Value = serde_json::from_slice(request_body_bytes(reserve)).unwrap();
    assert_eq!(
        body["attachmentScope"].as_str(),
        Some(fixture.session_id.as_str()),
        "Access fences attachment objects by conversation scope"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn deleting_a_session_releases_objects_and_fences_the_scope() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let removed = fixture
        .router
        .delete_session_attachments(&fixture.session_id)
        .await;
    assert_eq!(removed, 1);
    let captured = requests.lock().unwrap();
    assert_eq!(delete_requests(&captured), 1);
    let fences = fence_requests(&captured);
    assert_eq!(fences.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(request_body_bytes(fences[0])).unwrap();
    assert_eq!(body["host_id"], "host-1");
    assert_eq!(body["scope"], fixture.session_id);
    assert!(body["signed_at_unix_ms"].as_i64().is_some());
    assert!(!body["signature"].as_str().unwrap().is_empty());
    drop(captured);
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    assert!(fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap()
        .is_empty());
    server.abort();
}

#[tokio::test]
async fn opening_an_unknown_session_fences_nothing() {
    const UNKNOWN_SESSION: &str = "deadbeefdeadbeefdeadbeefdeadbeef";
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);

    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        UNKNOWN_SESSION,
        &fixture.handle,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::NotFound);

    let captured = requests.lock().unwrap();
    assert!(
        fence_requests(&captured).is_empty(),
        "an unknown session has no object to protect, so it must never fence"
    );
    assert!(
        captured.is_empty(),
        "an unknown session open must not call Access at all"
    );
    drop(captured);

    // No fence row and no attachment row were left behind for the unknown id.
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    assert!(fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, UNKNOWN_SESSION)
        .unwrap()
        .is_empty());
    server.abort();
}

#[tokio::test]
async fn repeated_unknown_session_opens_do_not_accumulate_fence_calls() {
    const UNKNOWN_SESSION: &str = "deadbeefdeadbeefdeadbeefdeadbeef";
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);

    for _ in 0..8 {
        let (code, _) = open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            UNKNOWN_SESSION,
            &fixture.handle,
        )
        .await
        .unwrap_err();
        assert_eq!(code, whalerein_proto::ErrorCode::NotFound);
    }

    let captured = requests.lock().unwrap();
    assert!(
        fence_requests(&captured).is_empty(),
        "repeated unknown-session opens must never accumulate Access fence rows"
    );
    assert!(
        captured.is_empty(),
        "repeated unknown-session opens must not emit any Access request"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn deleting_a_session_with_cached_rows_fences_once() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();

    assert_eq!(
        fixture
            .router
            .delete_session_attachments(&fixture.session_id)
            .await,
        1,
        "the cached row is removed before the fence"
    );
    assert_eq!(
        fixture
            .router
            .delete_session_attachments(&fixture.session_id)
            .await,
        0,
        "a repeat cleanup has no row left to remove"
    );

    let captured = requests.lock().unwrap();
    assert_eq!(
        fence_requests(&captured).len(),
        1,
        "a session that cached objects still fences exactly once"
    );
    assert_eq!(delete_requests(&captured), 1);
    drop(captured);
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    assert!(fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap()
        .is_empty());
    server.abort();
}

#[tokio::test]
async fn revoking_a_device_releases_its_objects() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let removed = fixture
        .router
        .delete_device_attachments(fixture.device_id.as_str())
        .await;
    assert_eq!(removed, 1);
    let captured = requests.lock().unwrap();
    assert_eq!(delete_requests(&captured), 1);
    assert!(
        fence_requests(&captured).is_empty(),
        "device revocation releases only its own objects; Access enforces the          device grant per object, so the shared scope stays valid for other devices"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn invalidated_attachment_cache_is_reuploaded_on_the_next_open() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(6).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.unwrap().key;

    // The conservative self-heal seam: a caller that learned the object is gone
    // drops the row by cache key. The next open must materialize a new object.
    let (_authority, cache_key) = cached_key(&fixture, &fixture_native(None), 5);
    assert!(fixture.router.invalidate_attachment_cache(&cache_key));

    let second = fixture.open().await.unwrap();
    assert_ne!(
        second.object.unwrap().key,
        first_key,
        "an invalidated object is uploaded again"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        6
    );
}

#[tokio::test]
async fn a_verified_cache_hit_reuses_the_object_without_a_new_upload() {
    let fixture = attachment_fixture().await;
    let (access, reserves, verifies, _deletes, server) =
        serve_verifying_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();

    let fresh = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_eq!(
        second.attachment_ref, fresh,
        "the fresh reference is restamped"
    );
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    assert_eq!(
        reserves.load(Ordering::SeqCst),
        1,
        "a verified cache hit must not reserve again"
    );
    assert_eq!(
        verifies.load(Ordering::SeqCst),
        1,
        "the cache hit verifies exactly once"
    );
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "byte metadata names the object before any native open"
    );
    server.abort();
}

#[tokio::test]
async fn a_missing_provider_object_is_evicted_deleted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(404).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_object = first
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    let first_key = first.object.as_ref().unwrap().key.clone();

    let fresh = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    let second_object = second
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "a provider 404 must re-materialize the object"
    );
    assert_ne!(
        second_object, first_object,
        "the replacement names a new Access object"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 2, "one replacement upload");
    assert_eq!(
        cache_hit_verify_requests(&captured),
        1,
        "only the cache hit verifies; the replacement upload does not"
    );
    assert_eq!(
        delete_requests(&captured),
        1,
        "the dead Access object is deleted before re-upload"
    );
    assert!(
        captured
            .iter()
            .filter(|request| recorded_request_line(request).starts_with("DELETE "))
            .all(|request| recorded_request_path(request).ends_with(&first_object)),
        "the delete names the old object id"
    );
    drop(captured);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 2);

    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the dead row is deleted before replacement");
    server.abort();
}

#[tokio::test]
async fn a_digest_mismatch_is_deleted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(409).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();

    let fresh = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "a 409 content mismatch must re-materialize the object"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 2);
    assert_eq!(cache_hit_verify_requests(&captured), 1);
    assert_eq!(delete_requests(&captured), 1);
    drop(captured);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 2);
    server.abort();
}

#[tokio::test]
async fn a_verify_server_error_fails_closed_without_serving_stale_metadata() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(500).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();

    let fresh = fixture.reseal(Some(5));
    let (code, detail) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Unavailable);
    assert!(detail.contains("verification"), "{detail}");
    let captured = requests.lock().unwrap();
    assert_eq!(
        cache_hit_verify_requests(&captured),
        3,
        "a 5xx is retried a bounded number of times"
    );
    assert_eq!(
        reserve_requests(&captured),
        1,
        "no re-upload on verify errors"
    );
    assert_eq!(delete_requests(&captured), 0);
    drop(captured);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the cache row survives a transient verify outage");
    // The cached key was never handed out again.
    assert!(!first_key.is_empty());
    server.abort();
}

#[tokio::test]
async fn invalidation_without_an_authority_is_a_noop() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    let router = HostRouter::new(hub, "host-1", HostIdentity::generate());
    assert!(!router.invalidate_attachment_cache("attachment-cache-key"));
}

#[tokio::test]
async fn concurrent_attachment_opens_upload_once() {
    let fixture = attachment_fixture().await;
    let (access, counter, server) =
        serve_counting_attachment_access(Duration::from_millis(80)).await;
    fixture.router.set_access(access);
    let (first, second, third, fourth) = tokio::join!(
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fixture.handle,
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fixture.handle,
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fixture.handle,
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fixture.handle,
        ),
    );
    let keys: Vec<Vec<u8>> = [first, second, third, fourth]
        .into_iter()
        .map(|result| result.unwrap().object.unwrap().key)
        .collect();
    for key in &keys[1..] {
        assert_eq!(key, &keys[0], "waiters reuse the leader's object");
    }
    assert_eq!(
        counter.load(Ordering::SeqCst),
        3,
        "one upload issues exactly reserve, put and ready"
    );
    server.abort();
}

#[tokio::test]
async fn attachment_open_without_object_transport_is_unavailable() {
    let fixture = attachment_fixture().await;
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Unavailable);
    assert!(detail.contains("not configured"), "{detail}");
}

#[tokio::test]
async fn attachment_open_rejects_a_malformed_session_or_handle() {
    let fixture = attachment_fixture().await;
    let (code, _) = fixture
        .router
        .attachment_open(
            &fixture.device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: "not-a-session".into(),
                }),
                attachment_ref: fixture.handle.clone(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::InvalidArgument);

    let (code, _) = fixture
        .router
        .attachment_open(
            &fixture.device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: fixture.session_id.clone(),
                }),
                attachment_ref: "not-a-handle".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::NotFound);
}

#[tokio::test]
async fn an_undecryptable_cached_attachment_key_is_evicted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(7).await;
    fixture.router.set_access(access);
    let first_key = fixture.open().await.unwrap().object.unwrap().key;
    {
        let connection = rusqlite::Connection::open(fixture.database()).unwrap();
        connection
            .execute("UPDATE attachment_objects SET key_sealed = X'00'", [])
            .unwrap();
    }
    let second_key = fixture.open().await.unwrap().object.unwrap().key;
    assert_ne!(second_key, first_key, "a corrupt key must be re-sealed");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        7
    );
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the corrupt row is deleted before replacement");
}

#[tokio::test]
async fn an_undecodable_cached_attachment_metadata_is_evicted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(7).await;
    fixture.router.set_access(access);
    let first_key = fixture.open().await.unwrap().object.unwrap().key;
    {
        let connection = rusqlite::Connection::open(fixture.database()).unwrap();
        connection
            .execute("UPDATE attachment_objects SET metadata = X'00'", [])
            .unwrap();
    }
    let second_key = fixture.open().await.unwrap().object.unwrap().key;
    assert_ne!(
        second_key, first_key,
        "corrupt metadata must trigger a re-upload"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        7
    );
}

#[tokio::test]
async fn a_rejected_attachment_upload_is_unavailable() {
    use tokio::io::AsyncWriteExt;

    let fixture = attachment_fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // A 500 is not an access-http manifest refusal: the reserve is sent
        // once and its status is reported instead of retrying without parts.
        let (mut stream, _) = listener.accept().await.unwrap();
        read_http_request(&mut stream)
            .await
            .expect("complete request");
        stream
            .write_all(
                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
    });
    fixture
        .router
        .set_access(crate::transport::access::AccessClient::new(format!(
            "http://{address}"
        )));
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Unavailable);
    assert!(detail.contains("upload failed"), "{detail}");
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "a failed upload closes the native handle exactly once"
    );
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a failed upload never persists a cache row");
    server.await.unwrap();
}

#[tokio::test]
async fn a_spool_write_failure_closes_the_native_handle_and_caches_nothing() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(0).await;
    fixture.router.set_access(access);
    fixture.router.fail_next_spool_writes();
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Internal);
    assert!(detail.contains("spool"), "{detail}");
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "a failed spool closes the native handle exactly once"
    );
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a failed spool never persists a cache row");
    server.abort();
}

#[tokio::test]
async fn an_attachment_insert_failure_closes_the_native_handle() {
    let fixture = attachment_fixture().await;
    // Fail the registration insert after the adapter has opened the native
    // handle. The Hub owns the handle from the moment `open_attachment`
    // returns, so a failed registration must release it instead of leaking it
    // until adapter restart or TTL reaping.
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_attachment_insert
             BEFORE INSERT ON attachments
             BEGIN
                 SELECT RAISE(ABORT, 'injected attachment insert failure');
             END;",
        )
        .unwrap();
    drop(connection);

    let native = crate::NativeAttachmentRef {
        attachment_id: "att-1".into(),
        media_type: "text/plain".into(),
        width: None,
        height: None,
        bytes: None,
        name: None,
    };
    let error = fixture
        .hub
        .attachment_open(&fixture.device_id, &fixture.session_id, &native)
        .await
        .expect_err("the injected registration failure must fail the open");
    assert!(
        error
            .to_string()
            .contains("injected attachment insert failure"),
        "the store failure must be surfaced: {error}"
    );
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "a failed registration must close the native handle exactly once"
    );
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
}

#[tokio::test]
async fn a_failed_pull_closes_the_native_handle_and_caches_nothing() {
    let fixture = attachment_fixture_full(
        crate::StoreKind::Isolated,
        true,
        None,
        false,
        "text/plain",
        None,
        true,
    )
    .await;
    let (access, server) = serve_fixed_attachment_access(0).await;
    fixture.router.set_access(access);
    let (code, detail) = fixture.open().await.unwrap_err();
    // A deterministic native rejection must not be retryable: it maps to the
    // same non-retryable scope outcome the adapter path uses.
    assert_eq!(code, whalerein_proto::ErrorCode::Forbidden);
    assert_ne!(code, whalerein_proto::ErrorCode::Internal);
    assert_eq!(detail, "scope_denied");
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "a failed pull closes the native handle exactly once"
    );
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a failed pull never persists a cache row");
    server.abort();
}

#[tokio::test]
async fn a_transient_attachment_open_failure_is_retryable_not_a_scope_denial() {
    let fixture = attachment_fixture_custom(
        crate::StoreKind::Isolated,
        true,
        None,
        false,
        "text/plain",
        None,
        false,
        |spec| {
            spec.with_attachment_open_error(|| {
                crate::AdapterError::Transport("socket closed".into())
            })
        },
    )
    .await;
    let (code, detail) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fixture.handle,
    )
    .await
    .unwrap_err();
    // A transient source failure is not authorization loss and must stay
    // retryable; only a definite native attachment rejection keeps the
    // non-retryable scope outcome.
    assert_eq!(
        code,
        whalerein_proto::ErrorCode::Internal,
        "{code:?} {detail}"
    );
    assert_ne!(code, whalerein_proto::ErrorCode::Forbidden);
    assert_ne!(detail, "scope_denied");
    assert!(
        detail.contains("attachment read failed (transport)"),
        "{detail}"
    );
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        0,
        "a failed open never creates a native handle to close"
    );
}

#[tokio::test]
async fn an_oversized_attachment_pull_reports_payload_too_large() {
    let fixture = attachment_fixture_custom(
        crate::StoreKind::Isolated,
        true,
        None,
        false,
        "text/plain",
        None,
        false,
        |spec| spec.with_attachment_pull_error_fn(|| crate::AdapterError::ResponseTooLarge),
    )
    .await;
    let (access, server) = serve_fixed_attachment_access(0).await;
    fixture.router.set_access(access);
    let (code, detail) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fixture.handle,
    )
    .await
    .unwrap_err();
    assert_eq!(
        code,
        whalerein_proto::ErrorCode::PayloadTooLarge,
        "{code:?} {detail}"
    );
    assert_ne!(code, whalerein_proto::ErrorCode::Forbidden);
    assert_eq!(detail, "source response exceeds the transport budget");
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "a failed pull closes the native handle exactly once"
    );
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a failed pull never persists a cache row");
    server.abort();
}

#[tokio::test]
async fn a_protocol_mismatched_attachment_read_is_an_upgrade_failure_not_scope_denied() {
    let fixture = attachment_fixture_custom(
        crate::StoreKind::Isolated,
        true,
        None,
        false,
        "text/plain",
        None,
        false,
        |spec| {
            spec.with_attachment_open_error(|| {
                crate::AdapterError::Rejected(crate::RejectCode::ProtocolMismatch)
            })
        },
    )
    .await;
    let (code, detail) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fixture.handle,
    )
    .await
    .unwrap_err();
    // DSH maps -32011 to Rejected(ProtocolMismatch): an upgrade failure, not
    // authorization loss. It must not look like forbidden/reauth.
    assert_eq!(
        code,
        whalerein_proto::ErrorCode::ProtocolVersionIncompatible,
        "{code:?} {detail}"
    );
    assert_ne!(code, whalerein_proto::ErrorCode::Forbidden);
    assert_eq!(detail, "protocol version incompatible");
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        0,
        "a rejected open never creates a native handle to close"
    );
}

#[tokio::test]
async fn unsupported_attachment_reads_are_unsupported_capability_not_scope_denied() {
    fn direct_unsupported() -> crate::AdapterError {
        crate::AdapterError::Unsupported
    }
    fn rejected_unsupported() -> crate::AdapterError {
        crate::AdapterError::Rejected(crate::RejectCode::Unsupported)
    }
    type OpenError = fn() -> crate::AdapterError;
    let cases: [(&str, OpenError); 2] = [
        ("direct AdapterError::Unsupported", direct_unsupported),
        ("AdapterError::Rejected(Unsupported)", rejected_unsupported),
    ];
    for (name, open_error) in cases {
        let fixture = attachment_fixture_custom(
            crate::StoreKind::Isolated,
            true,
            None,
            false,
            "text/plain",
            None,
            false,
            |spec| spec.with_attachment_open_error(open_error),
        )
        .await;
        let (code, detail) = open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fixture.handle,
        )
        .await
        .unwrap_err();
        // Both adapter spellings of "unsupported" are definite capability
        // failures, not native authorization loss or the scope_denied bucket.
        assert_eq!(
            code,
            whalerein_proto::ErrorCode::UnsupportedCapability,
            "{name}: {code:?} {detail}"
        );
        assert_ne!(
            code,
            whalerein_proto::ErrorCode::Forbidden,
            "{name}: unsupported must not be scope_denied"
        );
        assert_eq!(detail, "unsupported", "{name}");
        assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1, "{name}");
        assert_eq!(
            fixture.adapter.attachment_close_count("reg-a"),
            0,
            "{name}: a rejected open never creates a native handle to close"
        );
    }
}

#[tokio::test]
async fn a_rejected_attachment_open_is_forbidden_and_leaves_no_handle() {
    let fixture = attachment_fixture().await;
    let scope = fixture
        .router
        .attachment_scope(
            fixture.device_id.as_str(),
            Some(&crate::PublicSessionId::from_hex(&fixture.session_id).unwrap()),
            None,
        )
        .unwrap();
    // The Host sealed the reference, but it names an occurrence the Source does
    // not have, so the native open rejects it deterministically.
    let handle = fixture.router.seal_attachment(
        &scope,
        &crate::NativeAttachmentRef {
            attachment_id: "missing-att".into(),
            media_type: "text/plain".into(),
            width: None,
            height: None,
            bytes: None,
            name: None,
        },
    );
    let (code, detail) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &handle,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Forbidden);
    assert_ne!(code, whalerein_proto::ErrorCode::Internal);
    assert_eq!(detail, "scope_denied");
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        0,
        "a rejected open never creates a native handle to close"
    );
}

#[tokio::test]
async fn the_maintenance_reaper_closes_handles_that_outlive_the_ttl() {
    let fixture = attachment_fixture().await;
    let opened = fixture
        .hub
        .attachment_open(
            &fixture.device_id,
            &fixture.session_id,
            &fixture_native(None),
        )
        .await
        .unwrap();
    assert_eq!(open_attachments_in(&fixture), 1);
    fixture
        .router
        .run_attachment_maintenance_at(
            crate::util::now_unix_ms() + super::super::ATTACHMENT_OBJECT_TTL_MS + 1,
        )
        .await;
    assert_eq!(
        open_attachments_in(&fixture),
        0,
        "the reaper closes the row"
    );
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "the reaper asks the adapter to close the leaked native reader"
    );
    let _ = opened;
}

fn cached_key(
    fixture: &AttachmentFixture,
    native: &crate::NativeAttachmentRef,
    size: u64,
) -> (String, String) {
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let instance = fixture
        .hub
        .session_instance(fixture.device_id.as_str(), &fixture.session_id)
        .unwrap();
    let key = super::super::attachment_cache_key(
        &fixture.router.host_id,
        &authority,
        &instance,
        &fixture.session_id,
        fixture.device_id.as_str(),
        native,
        size,
    );
    (authority, key)
}

fn open_attachments_in(fixture: &AttachmentFixture) -> i64 {
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    connection
        .query_row(
            "SELECT COUNT(*) FROM attachments WHERE open = 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn attachment_object_cache_and_handle_expire_on_the_same_ttl() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_recorded_attachment_access(3).await;
    fixture.router.set_access(access);

    // Exercise both the pre-flight lookup and the in-flight lookup for a
    // byte-bearing handle: this first open misses both and uploads.
    let handle = fixture.reseal(Some(5));
    let before = crate::util::now_unix_ms();
    let metadata = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &handle,
    )
    .await
    .unwrap();
    let after = crate::util::now_unix_ms();
    let ttl = super::super::ATTACHMENT_OBJECT_TTL_MS;
    let payload = metadata.object.as_ref().unwrap().object.as_ref().unwrap();
    assert_eq!(metadata.expires_at_unix_ms, payload.expires_at_unix_ms);
    assert!(metadata.expires_at_unix_ms >= before + ttl);
    assert!(metadata.expires_at_unix_ms <= after + ttl);
    assert!(
        metadata.expires_at_unix_ms > before + 300_000,
        "the hidden five-minute cap must be gone"
    );

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 3);
    let reserve: serde_json::Value = serde_json::from_str(request_body(&requests[0])).unwrap();
    assert_eq!(
        reserve["expiresAtUnixMs"].as_i64(),
        Some(metadata.expires_at_unix_ms)
    );

    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let row_expiry: i64 = connection
        .query_row("SELECT expires_at FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(row_expiry, metadata.expires_at_unix_ms);

    let handle_before = crate::util::now_unix_ms();
    let handle = fixture.reseal(None);
    let handle_after = crate::util::now_unix_ms();
    let handle_expiry =
        crate::transport::attachment_handle::expiry_for_test(&fixture.identity, &handle).unwrap();
    assert!(handle_expiry >= handle_before + ttl);
    assert!(handle_expiry <= handle_after + ttl);
}

#[tokio::test]
async fn a_fresh_sealed_reference_reuses_the_cached_object_and_closes_the_native_handle() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(4).await;
    fixture.router.set_access(access);

    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 1);

    // A fresh history read mints a different sealed handle for the same native
    // attachment. It must hit the durable object and close the handle it had to
    // open because the handle carried no byte count.
    let fresh = fixture.reseal(None);
    assert_ne!(fresh, fixture.handle);
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_eq!(
        second.attachment_ref, fresh,
        "the fresh reference is restamped"
    );
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 2);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 2);
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        4,
        "one upload and one verify only"
    );
}

#[tokio::test]
async fn a_cache_hit_with_byte_metadata_never_opens_a_native_handle() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(4).await;
    fixture.router.set_access(access);

    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 1);

    let fresh = fixture.reseal(Some(5));
    assert_ne!(fresh, fixture.handle);
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_eq!(second.attachment_ref, fresh);
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "byte metadata names the object before any native open"
    );
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 1);
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        4,
        "one upload and one verify only"
    );
}

#[tokio::test]
async fn an_unexpired_cached_object_survives_past_the_old_five_minute_cap() {
    let fixture = attachment_fixture().await;
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let instance = fixture
        .hub
        .session_instance(fixture.device_id.as_str(), &fixture.session_id)
        .unwrap();
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let native = fixture_native(Some(5));
    let cache_key = super::super::attachment_cache_key(
        &fixture.router.host_id,
        &authority,
        &instance,
        &fixture.session_id,
        fixture.device_id.as_str(),
        &native,
        5,
    );
    let now = crate::util::now_unix_ms();
    let expires_at = now + 10 * 60 * 1000;
    let key = [9u8; 32];
    fixture.router.persist_attachment_object(
        &authority,
        &cache_key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &cached_attachment_metadata(&session, expires_at, expires_at),
        &key,
        expires_at,
    );

    // No Access client is configured: only a cache hit can succeed.
    let fresh = fixture.reseal(Some(5));
    let metadata = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_eq!(metadata.attachment_ref, fresh);
    assert_eq!(metadata.expires_at_unix_ms, expires_at);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 0);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 0);
}

#[tokio::test]
async fn an_expired_payload_reference_is_evicted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(7).await;
    fixture.router.set_access(access);

    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    let (authority, cache_key) = cached_key(&fixture, &fixture_native(None), 5);
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let now = crate::util::now_unix_ms();
    // The row claims a long lifetime but the Access reference has expired.
    let metadata = cached_attachment_metadata(&session, now + 10 * 60 * 1000, now - 1);
    fixture.router.persist_attachment_object(
        &authority,
        &cache_key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &metadata,
        &[4u8; 32],
        now + 10 * 60 * 1000,
    );

    let second = fixture.open().await.unwrap();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "an expired payload reference must be re-uploaded"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        7
    );
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the expired reference row is replaced");
}

#[tokio::test]
async fn concurrent_opens_with_fresh_references_share_one_upload() {
    let fixture = attachment_fixture().await;
    let (access, counter, server) =
        serve_counting_attachment_access(Duration::from_millis(80)).await;
    fixture.router.set_access(access);
    let handles = [
        fixture.reseal(None),
        fixture.reseal(None),
        fixture.reseal(None),
        fixture.reseal(None),
    ];
    let (first, second, third, fourth) = tokio::join!(
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &handles[0],
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &handles[1],
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &handles[2],
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &handles[3],
        ),
    );
    let responses: Vec<_> = [first, second, third, fourth]
        .into_iter()
        .map(Result::unwrap)
        .collect();
    for (index, response) in responses.iter().enumerate() {
        assert_eq!(
            response.attachment_ref, handles[index],
            "each concurrent waiter must receive its own requested attachment_ref"
        );
    }
    let keys: Vec<Vec<u8>> = responses
        .into_iter()
        .map(|response| response.object.unwrap().key)
        .collect();
    for key in &keys[1..] {
        assert_eq!(key, &keys[0], "waiters reuse the leader's object");
    }
    assert_eq!(
        counter.load(Ordering::SeqCst),
        3,
        "one upload issues exactly reserve, put and ready"
    );
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "one native open for every fresh handle"
    );
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 1);
    server.abort();
}

#[test]
fn attachment_cache_key_is_stable_bounded_and_scope_sensitive() {
    let native = fixture_native(Some(5));
    let key = super::super::attachment_cache_key(
        "host",
        "authority",
        "instance",
        "session",
        "device",
        &native,
        99,
    );
    assert_eq!(key.len(), 64, "the cache key stays one bounded digest");
    assert_eq!(
        key,
        super::super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &native,
            99
        )
    );
    assert_eq!(
        key,
        super::super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &native,
            1234
        ),
        "native bytes win over the opened-size fallback"
    );

    let mut other = native.clone();
    other.attachment_id = "att-2".into();
    assert_ne!(
        key,
        super::super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &other,
            99
        )
    );
    let mut other = native.clone();
    other.media_type = "image/png".into();
    assert_ne!(
        key,
        super::super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &other,
            99
        )
    );
    let mut other = native.clone();
    other.bytes = Some(6);
    assert_ne!(
        key,
        super::super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &other,
            5
        )
    );
    // Content-addressed Sources can reuse one native id and byte length while
    // presenting a different display name; the cache must not return the
    // first name for the second occurrence.
    let mut renamed = native.clone();
    renamed.name = Some("report.txt".into());
    assert_ne!(
        key,
        super::super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &renamed,
            99
        )
    );
    assert_ne!(
        key,
        super::super::attachment_cache_key(
            "host",
            "authority",
            "other",
            "session",
            "device",
            &native,
            99
        )
    );
    assert_ne!(
        key,
        super::super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "other",
            "device",
            &native,
            99
        )
    );
    assert_ne!(
        key,
        super::super::attachment_cache_key(
            "other",
            "authority",
            "instance",
            "session",
            "device",
            &native,
            99
        )
    );

    let no_bytes = fixture_native(None);
    assert_eq!(
        super::super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &no_bytes,
            5
        ),
        super::super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &native,
            5
        ),
        "an opened-size fallback matches the equivalent byte-bearing identity"
    );
}

fn plan_reference(payload: &[u8]) -> whalerein_proto::PayloadReference {
    use sha2::{Digest as _, Sha256};
    whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        owner_node_id: "access-node-1".into(),
        ciphertext_bytes: payload.len() as u64,
        sha256: Sha256::digest(payload).to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        purpose: whalerein_proto::PayloadPurpose::Request as i32,
    }
}

/// Serve one S3 plan exchange: the object route answers with a plan that
/// matches `plan_payload`, and the provider route answers `provider_body` with
/// its real content length.
async fn serve_plan_then_provider_body(
    plan_payload: &[u8],
    provider_body: Vec<u8>,
) -> (String, tokio::task::JoinHandle<()>) {
    use base64::Engine as _;
    use sha2::{Digest as _, Sha256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let plan = serde_json::json!({
        "url": format!("http://{address}/provider/object"),
        "headers": [],
        "expiresAtUnixMs": (crate::util::now_unix_ms() + 60_000).to_string(),
        "ciphertextBytes": plan_payload.len().to_string(),
        "sha256": base64::engine::general_purpose::STANDARD.encode(Sha256::digest(plan_payload)),
        "ownerNodeId": "access-node-1",
    })
    .to_string();
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 8192];
            let mut read = 0;
            loop {
                let count = stream.read(&mut buffer[read..]).await.unwrap();
                read += count;
                if String::from_utf8_lossy(&buffer[..read]).contains("\r\n\r\n") {
                    break;
                }
            }
            let (content_type, body) = if index == 0 {
                ("application/json", plan.clone().into_bytes())
            } else {
                ("application/octet-stream", provider_body.clone())
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    (format!("http://{address}"), server)
}

fn referenced_body_request(
    device: &super::Device,
    request_id: &str,
    reference: whalerein_proto::PayloadReference,
) -> HostRequest {
    let mut request = request(request_id, RequestKind::Query, device, Vec::new());
    request.body_reference = Some(reference);
    request
}

/// A referenced body that disagrees with its declared length or digest must
/// classify as `InvalidArgument` whichever representation Access chose: the
/// S3 download plan is not allowed to surface an integrity failure as an
/// unavailable body while the raw stream reports an invalid argument.
#[tokio::test]
async fn referenced_download_plan_integrity_failures_are_invalid_argument() {
    let (_hub, router, device) = fixture().await;

    // Provider body longer than the planned and declared length.
    let payload = b"01234567".to_vec();
    let (url, server) = serve_plan_then_provider_body(&payload, b"0123456789".to_vec()).await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let result = router
        .handle(referenced_body_request(
            &device,
            "ref-plan-overlength",
            plan_reference(&payload),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        ErrorCode::InvalidArgument as i32,
        "an over-length download-plan body is an invalid argument"
    );
    server.await.unwrap();

    // Same length, wrong digest.
    let payload = b"expected-ciphertext".to_vec();
    let tampered = vec![b'x'; payload.len()];
    let (url, server) = serve_plan_then_provider_body(&payload, tampered).await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let result = router
        .handle(referenced_body_request(
            &device,
            "ref-plan-digest",
            plan_reference(&payload),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        ErrorCode::InvalidArgument as i32,
        "a digest-mismatched download-plan body is an invalid argument"
    );
    server.await.unwrap();

    // Provider body shorter than the planned and declared length.
    let payload = b"0123456789abcdef".to_vec();
    let (url, server) = serve_plan_then_provider_body(&payload, b"0123456789".to_vec()).await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let result = router
        .handle(referenced_body_request(
            &device,
            "ref-plan-short",
            plan_reference(&payload),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        ErrorCode::InvalidArgument as i32,
        "a length-mismatched download-plan body is an invalid argument"
    );
    server.await.unwrap();

    // The raw-stream equivalent keeps the same classification.
    let (url, server) = serve_relay_bytes(vec![9u8; 10]).await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let mut reference = whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        ciphertext_bytes: 8,
        ..Default::default()
    };
    reference.sha256 = vec![0u8; 32];
    let result = router
        .handle(referenced_body_request(
            &device,
            "ref-raw-overlength",
            reference,
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        ErrorCode::InvalidArgument as i32,
        "a raw-stream over-length body is an invalid argument"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn expired_attachment_handle_returns_expired_not_not_found() {
    let fixture = attachment_fixture().await;
    let scope = fixture
        .router
        .attachment_scope(
            fixture.device_id.as_str(),
            Some(&crate::PublicSessionId::from_hex(&fixture.session_id).unwrap()),
            Some(fixture.instance.as_str()),
        )
        .unwrap();
    let expired_handle = crate::transport::attachment_handle::seal(
        &fixture.identity,
        &scope,
        &crate::NativeAttachmentRef {
            attachment_id: "att-expired".into(),
            media_type: "image/png".into(),
            width: None,
            height: None,
            bytes: Some(42),
            name: Some("old.png".into()),
        },
        crate::util::now_unix_ms() - 1_000,
    );
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &expired_handle,
    )
    .await
    .unwrap_err();
    assert_eq!(
        code,
        whalerein_proto::ErrorCode::Expired,
        "an expired attachment handle must report Expired so Core can re-seal it"
    );
}
