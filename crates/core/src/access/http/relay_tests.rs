use super::*;
use crate::access::transport::resolve_reference;
use crate::api::test_support::{read_request, MockRequest, MockResponse, MockServer};
use md5::{Digest as _, Md5};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use whalerein_proto::{
    PayloadPurpose, PayloadReference, RelayObject, RelayObjectDeleteResult,
    RelayObjectDownloadPlan, RelayObjectFinishRequest, RelayObjectHeader, RelayObjectPartGrant,
    RelayObjectReservation, RelayObjectReserveRequest,
};

fn expired_reference(bytes: &[u8]) -> PayloadReference {
    PayloadReference {
        object_id: "b".repeat(32),
        owner_node_id: "node-1".into(),
        ciphertext_bytes: bytes.len() as u64,
        sha256: crate::util::sha256(bytes).to_vec(),
        expires_at_unix_ms: 1,
        purpose: PayloadPurpose::Result as i32,
    }
}

fn live_reference(bytes: &[u8]) -> PayloadReference {
    let mut reference = expired_reference(bytes);
    reference.expires_at_unix_ms = now_unix_ms() + 60_000;
    reference
}

fn reserve_request(body: &[u8]) -> RelayObjectReserveRequest {
    RelayObjectReserveRequest {
        relay_version: RELAY_EPOCH_V6,
        host_id: "h".into(),
        device_id: "d".into(),
        session_id: String::new(),
        channel_id: "c".into(),
        purpose: PayloadPurpose::Result as i32,
        part_id: String::new(),
        ciphertext_bytes: body.len() as u64,
        sha256: crate::util::sha256(body).to_vec(),
        expires_at_unix_ms: 9,
        signed_at_unix_ms: 0,
        signature: Vec::new(),
        request_id: String::new(),
        enrollment_generation: 0,
        connection_ref: String::new(),
        part_intents: Vec::new(),
    }
}

struct RawResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawResponse {
    fn json<T: serde::Serialize>(status: u16, value: &T) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: serde_json::to_vec(value).unwrap(),
        }
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }
}

/// A minimal HTTP/1.1 fixture that can script status, headers and body.
/// The shared Access mock always reports `Content-Type: application/json`,
/// so direct-provider behavior (ETag, media-type selection) needs this.
struct RawServer {
    url: Url,
    task: tokio::task::JoinHandle<()>,
}

impl RawServer {
    async fn start(handler: impl Fn(MockRequest) -> RawResponse + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    if let Some(request) = read_request(&mut stream).await {
                        let response = handler(request);
                        let reason = if response.status < 300 { "OK" } else { "Error" };
                        let mut head = format!(
                            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            response.status,
                            reason,
                            response.body.len()
                        );
                        for (name, value) in response.headers {
                            head.push_str(&format!("{name}: {value}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(&response.body).await;
                        let _ = stream.shutdown().await;
                    }
                });
            }
        });
        Self {
            url: Url::parse(&format!("http://{address}")).unwrap(),
            task,
        }
    }

    fn url(&self) -> Url {
        self.url.clone()
    }
}

impl Drop for RawServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn shared_base() -> Arc<Mutex<Option<String>>> {
    Arc::new(Mutex::new(None))
}

fn base_url(shared: &Arc<Mutex<Option<String>>>) -> String {
    shared
        .lock()
        .unwrap()
        .clone()
        .expect("base url")
        .trim_end_matches('/')
        .to_owned()
}

#[tokio::test]
async fn probes_with_parts_then_retries_once_without_them_for_an_http_deployment() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed = calls.clone();
    let object_id = "c".repeat(32);
    let served = object_id.clone();
    let body = b"cipher-!".to_vec();
    let served_body = body.clone();
    let server = RawServer::start(move |mock| {
        observed
            .lock()
            .unwrap()
            .push(format!("{} {}", mock.method, mock.path));
        match (mock.method.as_str(), mock.path.as_str()) {
            ("POST", "/v1/relay/objects") => {
                let reserve: RelayObjectReserveRequest =
                    serde_json::from_slice(&mock.body).unwrap();
                assert_eq!(reserve.relay_version, RELAY_EPOCH_V6);
                if reserve.part_intents.is_empty() {
                    assert_eq!(mock.headers.get("whalerein-relay-epoch").unwrap(), "6");
                    return RawResponse::json(
                        200,
                        &RelayObjectReservation {
                            object_id: served.clone(),
                            owner_node_id: "node-1".into(),
                            upload_path: format!("/v1/relay/objects/{served}"),
                            max_bytes: 8,
                            expires_at_unix_ms: 9,
                            upload_timeout_ms: 5_000,
                            ..Default::default()
                        },
                    );
                }
                // The first probe always declares the exact manifest.
                assert_eq!(reserve.part_intents.len(), 1);
                assert_eq!(reserve.part_intents[0].part_number, 1);
                assert_eq!(reserve.part_intents[0].part_bytes, 8);
                // An `access-http` deployment rejects parts by contract,
                // and the client retries the same reservation once.
                RawResponse::json(
                    409,
                    &whalerein_proto::ErrorResponse {
                        code: ErrorCode::Conflict as i32,
                        message: "parts are not supported".into(),
                        reason: "contract_mismatch".into(),
                        ..Default::default()
                    },
                )
            }
            ("PUT", path) if path == format!("/v1/relay/objects/{served}") => {
                assert_eq!(mock.headers.get("whalerein-relay-epoch").unwrap(), "6");
                assert_eq!(mock.headers.get("content-length").unwrap(), "8");
                assert_eq!(
                    mock.headers.get("authorization").unwrap(),
                    "Bearer device-token"
                );
                assert_eq!(mock.body, served_body);
                RawResponse::empty(204)
            }
            ("POST", path) if path == format!("/v1/relay/objects/{served}/finish") => {
                let finish: RelayObjectFinishRequest = serde_json::from_slice(&mock.body).unwrap();
                assert!(finish.completed_parts.is_empty());
                RawResponse::json(
                    200,
                    &RelayObject {
                        object_id: served.clone(),
                        owner_node_id: "node-1".into(),
                        purpose: PayloadPurpose::Result as i32,
                        ciphertext_bytes: 8,
                        sha256: crate::util::sha256(b"cipher-!").to_vec(),
                        expires_at_unix_ms: 9,
                    },
                )
            }
            _ => RawResponse::empty(404),
        }
    })
    .await;
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let object = client
        .publish_relay_object(&reserve_request(&body), &body)
        .await
        .unwrap();
    assert_eq!(object.object_id, object_id);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            "POST /v1/relay/objects".to_owned(),
            "POST /v1/relay/objects".to_owned(),
            format!("PUT /v1/relay/objects/{object_id}"),
            format!("POST /v1/relay/objects/{object_id}/finish"),
        ]
    );
}

#[tokio::test]
async fn uploads_every_part_with_listed_headers_and_finishes_the_manifest() {
    let base = shared_base();
    let served_base = base.clone();
    let object_id = "d".repeat(32);
    let served_object = object_id.clone();
    let finish_object = object_id.clone();
    let body = vec![7u8; RELAY_OBJECT_PART_BYTES + 5];
    let served_body = body.clone();
    let expected_digest = crate::util::sha256(&body).to_vec();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed = calls.clone();
    let expected_first_md5 = Md5::digest(&body[..RELAY_OBJECT_PART_BYTES]).to_vec();
    let expected_last_md5 = Md5::digest(&body[RELAY_OBJECT_PART_BYTES..]).to_vec();
    let server = RawServer::start(move |mock| {
        observed
            .lock()
            .unwrap()
            .push(format!("{} {}", mock.method, mock.path));
        match (mock.method.as_str(), mock.path.as_str()) {
            ("POST", "/v1/relay/objects") => {
                let reserve: RelayObjectReserveRequest =
                    serde_json::from_slice(&mock.body).unwrap();
                assert_eq!(reserve.part_intents.len(), 2);
                assert_eq!(reserve.part_intents[0].part_bytes, 8 * 1024 * 1024);
                assert_eq!(reserve.part_intents[0].md5, expected_first_md5);
                assert_eq!(reserve.part_intents[1].part_number, 2);
                assert_eq!(reserve.part_intents[1].part_bytes, 5);
                assert_eq!(reserve.part_intents[1].md5, expected_last_md5);
                let grants = reserve
                    .part_intents
                    .iter()
                    .map(|part| RelayObjectPartGrant {
                        part_number: part.part_number,
                        part_bytes: part.part_bytes,
                        md5: part.md5.clone(),
                        url: format!("{}/part/{}", base_url(&served_base), part.part_number),
                        headers: vec![
                            RelayObjectHeader {
                                name: "Content-Length".into(),
                                value: part.part_bytes.to_string(),
                            },
                            RelayObjectHeader {
                                name: "Content-MD5".into(),
                                value: base64::engine::general_purpose::STANDARD.encode(&part.md5),
                            },
                            RelayObjectHeader {
                                name: "x-provider".into(),
                                value: "yes".into(),
                            },
                        ],
                        expires_at_unix_ms: now_unix_ms() + 60_000,
                    })
                    .collect();
                RawResponse::json(
                    200,
                    &RelayObjectReservation {
                        object_id: served_object.clone(),
                        owner_node_id: "node-1".into(),
                        upload_path: String::new(),
                        max_bytes: served_body.len() as u64,
                        expires_at_unix_ms: now_unix_ms() + 60_000,
                        upload_timeout_ms: 5_000,
                        upload_parts: grants,
                        upload_id: "upload-1".into(),
                        part_expires_at_unix_ms: now_unix_ms() + 60_000,
                    },
                )
            }
            ("PUT", "/part/1") => {
                assert_eq!(mock.body.len(), RELAY_OBJECT_PART_BYTES);
                assert_part_headers(&mock, &expected_first_md5);
                RawResponse {
                    status: 200,
                    headers: vec![("ETag".into(), "\"etag-1\"".into())],
                    body: Vec::new(),
                }
            }
            ("PUT", "/part/2") => {
                assert_eq!(mock.body, &served_body[RELAY_OBJECT_PART_BYTES..]);
                assert_part_headers(&mock, &expected_last_md5);
                RawResponse {
                    status: 200,
                    headers: vec![("ETag".into(), "\"etag-2\"".into())],
                    body: Vec::new(),
                }
            }
            ("POST", path) if path == format!("/v1/relay/objects/{finish_object}/finish") => {
                let finish: RelayObjectFinishRequest = serde_json::from_slice(&mock.body).unwrap();
                assert_eq!(
                    finish
                        .completed_parts
                        .iter()
                        .map(|part| (part.part_number, part.etag.as_str(), part.part_bytes))
                        .collect::<Vec<_>>(),
                    vec![
                        (1, "\"etag-1\"", RELAY_OBJECT_PART_BYTES as u64),
                        (2, "\"etag-2\"", 5),
                    ]
                );
                RawResponse::json(
                    200,
                    &RelayObject {
                        object_id: finish_object.clone(),
                        owner_node_id: "node-1".into(),
                        purpose: PayloadPurpose::Result as i32,
                        ciphertext_bytes: served_body.len() as u64,
                        sha256: expected_digest.clone(),
                        expires_at_unix_ms: now_unix_ms() + 60_000,
                    },
                )
            }
            _ => RawResponse::empty(404),
        }
    })
    .await;
    *base.lock().unwrap() = Some(server.url().to_string());
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let object = client
        .publish_relay_object(&reserve_request(&body), &body)
        .await
        .unwrap();
    assert_eq!(object.object_id, object_id);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            "POST /v1/relay/objects".to_owned(),
            "PUT /part/1".to_owned(),
            "PUT /part/2".to_owned(),
            format!("POST /v1/relay/objects/{object_id}/finish"),
        ]
    );
}

fn assert_part_headers(mock: &MockRequest, md5: &[u8]) {
    // The provider URL receives every planned header verbatim and never
    // the WhaleRein bearer or trace header.
    assert_eq!(
        mock.headers.get("content-md5").unwrap(),
        &base64::engine::general_purpose::STANDARD.encode(md5)
    );
    assert_eq!(mock.headers.get("x-provider").unwrap(), "yes");
    assert!(!mock.headers.contains_key("authorization"));
    assert!(!mock.headers.contains_key("x-whalerein-trace-id"));
}

#[tokio::test]
async fn a_json_download_plan_fetches_the_signed_url_and_verifies_the_bytes() {
    let body = b"payload".to_vec();
    let base = shared_base();
    let served_base = base.clone();
    let signed_calls = Arc::new(Mutex::new(0u32));
    let observed_signed = signed_calls.clone();
    let object_id = "b".repeat(32);
    let served_object = object_id.clone();
    let plan_body = body.clone();
    let server = MockServer::start(Arc::new(move |mock| {
        match (mock.method.as_str(), mock.path.as_str()) {
            ("GET", path) if path == format!("/v1/relay/objects/{served_object}") => {
                assert!(mock
                    .headers
                    .get("accept")
                    .unwrap()
                    .contains("application/json"));
                MockResponse::json(
                    200,
                    &RelayObjectDownloadPlan {
                        url: format!("{}/signed/object", base_url(&served_base)),
                        headers: vec![RelayObjectHeader {
                            name: "x-signed".into(),
                            value: "yes".into(),
                        }],
                        expires_at_unix_ms: now_unix_ms() + 60_000,
                        ciphertext_bytes: plan_body.len() as u64,
                        sha256: crate::util::sha256(&plan_body).to_vec(),
                        owner_node_id: "node-1".into(),
                    },
                )
            }
            ("GET", "/signed/object") => {
                *observed_signed.lock().unwrap() += 1;
                assert_eq!(mock.headers.get("x-signed").unwrap(), "yes");
                assert!(!mock.headers.contains_key("authorization"));
                MockResponse {
                    status: 200,
                    body: plan_body.clone(),
                    delay_ms: 0,
                }
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    *base.lock().unwrap() = Some(server.url().to_string());
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let bytes = resolve_reference(&client, &live_reference(b"payload"), 1024)
        .await
        .unwrap();
    assert_eq!(bytes, body);
    assert_eq!(*signed_calls.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_mismatched_or_expired_download_plan_is_rejected_before_the_signed_url() {
    for mutate in ["owner", "length", "digest", "expired", "url"] {
        let signed_calls = Arc::new(Mutex::new(0u32));
        let observed_signed = signed_calls.clone();
        let base = shared_base();
        let served_base = base.clone();
        let object_id = "b".repeat(32);
        let served_object = object_id.clone();
        let server = MockServer::start(Arc::new(move |mock| {
            match (mock.method.as_str(), mock.path.as_str()) {
                ("GET", path) if path == format!("/v1/relay/objects/{served_object}") => {
                    let mut plan = RelayObjectDownloadPlan {
                        url: format!("{}/signed/object", base_url(&served_base)),
                        headers: Vec::new(),
                        expires_at_unix_ms: now_unix_ms() + 60_000,
                        ciphertext_bytes: 7,
                        sha256: crate::util::sha256(b"payload").to_vec(),
                        owner_node_id: "node-1".into(),
                    };
                    match mutate {
                        "owner" => plan.owner_node_id = "other".into(),
                        "length" => plan.ciphertext_bytes = 8,
                        "digest" => plan.sha256 = vec![0; 32],
                        "expired" => plan.expires_at_unix_ms = now_unix_ms() - 1,
                        "url" => plan.url.clear(),
                        _ => unreachable!(),
                    }
                    MockResponse::json(200, &plan)
                }
                ("GET", "/signed/object") => {
                    *observed_signed.lock().unwrap() += 1;
                    MockResponse {
                        status: 200,
                        body: b"payload".to_vec(),
                        delay_ms: 0,
                    }
                }
                _ => MockResponse::empty(404),
            }
        }))
        .await;
        *base.lock().unwrap() = Some(server.url().to_string());
        let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
        let error = client
            .fetch_relay_object(&live_reference(b"payload"))
            .await
            .unwrap_err();
        assert_eq!(error.kind, AccessErrorKind::Protocol, "{mutate}");
        assert_eq!(*signed_calls.lock().unwrap(), 0, "{mutate}");
    }
}

#[tokio::test]
async fn fetching_an_expired_reference_fails_before_any_request() {
    let calls = Arc::new(Mutex::new(0u32));
    let observed = calls.clone();
    let server = RawServer::start(move |_| {
        *observed.lock().unwrap() += 1;
        RawResponse {
            status: 200,
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body: b"payload".to_vec(),
        }
    })
    .await;
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let error = client
        .fetch_relay_object(&expired_reference(b"payload"))
        .await
        .unwrap_err();
    assert_eq!(error.code, Some(whalerein_proto::ErrorCode::Expired));
    assert_eq!(
        *calls.lock().unwrap(),
        0,
        "an expired reference must not reach Access"
    );
    server.task.abort();
}

#[tokio::test]
async fn rejects_unexpected_response_shapes_and_unverified_stream_bytes() {
    let bodies = [
        // JSON content type with a body that is not a plan.
        ("application/json", b"ciphertext".to_vec()),
        // A stream on a JSON-shaped request is just bytes, so a declared
        // length/digest mismatch still fails before completion.
        ("application/octet-stream", b"pa".to_vec()),
        // Neither supported representation is a typed error.
        ("text/plain", b"payload".to_vec()),
    ];
    for (content_type, body) in bodies {
        let server = RawServer::start(move |_| RawResponse {
            status: 200,
            headers: vec![("Content-Type".into(), content_type.into())],
            body: body.clone(),
        })
        .await;
        let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
        let error = client
            .fetch_relay_object(&live_reference(b"payload"))
            .await
            .unwrap_err();
        assert_eq!(error.kind, AccessErrorKind::Protocol);
    }
}

#[tokio::test]
async fn a_part_grant_that_disagrees_with_the_manifest_never_uploads() {
    let base = shared_base();
    let served_base = base.clone();
    let body = b"cipher-!".to_vec();
    let max_bytes = body.len() as u64;
    let puts = Arc::new(Mutex::new(0u32));
    let observed_puts = puts.clone();
    let object_id = "e".repeat(32);
    let server = RawServer::start(
        move |mock| match (mock.method.as_str(), mock.path.as_str()) {
            ("POST", "/v1/relay/objects") => {
                let reserve: RelayObjectReserveRequest =
                    serde_json::from_slice(&mock.body).unwrap();
                let part = &reserve.part_intents[0];
                RawResponse::json(
                    200,
                    &RelayObjectReservation {
                        object_id: object_id.clone(),
                        owner_node_id: "node-1".into(),
                        upload_path: String::new(),
                        max_bytes,
                        expires_at_unix_ms: now_unix_ms() + 60_000,
                        upload_timeout_ms: 5_000,
                        upload_parts: vec![RelayObjectPartGrant {
                            part_number: part.part_number,
                            part_bytes: part.part_bytes,
                            // The grant names different bytes than the frozen
                            // manifest, so the client refuses to upload.
                            md5: vec![0; 16],
                            url: format!("{}/part/1", base_url(&served_base)),
                            headers: Vec::new(),
                            expires_at_unix_ms: now_unix_ms() + 60_000,
                        }],
                        upload_id: "upload-1".into(),
                        part_expires_at_unix_ms: now_unix_ms() + 60_000,
                    },
                )
            }
            ("PUT", _) => {
                *observed_puts.lock().unwrap() += 1;
                RawResponse::empty(200)
            }
            ("DELETE", _) => RawResponse::json(200, &RelayObjectDeleteResult { cancelled: true }),
            _ => RawResponse::empty(404),
        },
    )
    .await;
    *base.lock().unwrap() = Some(server.url().to_string());
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let error = client
        .publish_relay_object(&reserve_request(&body), &body)
        .await
        .unwrap_err();
    assert_eq!(error.kind, AccessErrorKind::Protocol);
    assert_eq!(*puts.lock().unwrap(), 0);
}

#[tokio::test]
async fn resolves_an_exact_stream_and_rejects_truncation_and_corruption() {
    for (body, expected) in [
        (b"payload".to_vec(), true),
        (b"payloa".to_vec(), false),
        (b"PAYLOAD".to_vec(), false),
    ] {
        let served = body.clone();
        let server = MockServer::start(Arc::new(move |_| MockResponse {
            status: 200,
            body: served.clone(),
            delay_ms: 0,
        }))
        .await;
        let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
        let resolved = resolve_reference(&client, &live_reference(b"payload"), 1024).await;
        assert_eq!(resolved.is_ok(), expected, "{body:?}");
    }

    // A stream longer than the reserved length is rejected before it can
    // become a complete object.
    let server = MockServer::start(Arc::new(|_| MockResponse {
        status: 200,
        body: b"payload-plus".to_vec(),
        delay_ms: 0,
    }))
    .await;
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    assert!(
        resolve_reference(&client, &live_reference(b"payload"), 1024)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn streams_a_direct_object_and_verifies_the_reference() {
    let body = (0..(3 * 1024 * 1024 + 17))
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let served = body.clone();
    let server = RawServer::start(move |mock| {
        assert_eq!(mock.method, "GET");
        assert!(mock
            .headers
            .get("accept")
            .unwrap()
            .contains("application/octet-stream"));
        assert_eq!(
            mock.headers.get("authorization").unwrap(),
            "Bearer device-token"
        );
        assert_eq!(mock.headers.get("whalerein-relay-epoch").unwrap(), "6");
        RawResponse {
            status: 200,
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body: served.clone(),
        }
    })
    .await;
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let reference = live_reference(&body);
    let mut received = Vec::new();
    let mut chunks = 0usize;
    client
        .stream_relay_object(&reference, |chunk| {
            chunks += 1;
            received.extend_from_slice(chunk);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(received, body);
    assert!(chunks >= 1);
}

#[tokio::test]
async fn streams_a_signed_plan_object_without_forwarding_the_bearer() {
    let base = shared_base();
    let served_base = base.clone();
    let body = b"plan-stream-object".to_vec();
    let plan_body = body.clone();
    let plan_sha = crate::util::sha256(&body).to_vec();
    let object_id = "b".repeat(32);
    let server = RawServer::start(
        move |mock| match (mock.method.as_str(), mock.path.as_str()) {
            ("GET", path) if path == format!("/v1/relay/objects/{object_id}") => RawResponse::json(
                200,
                &RelayObjectDownloadPlan {
                    url: format!("{}/signed/object", base_url(&served_base)),
                    headers: vec![RelayObjectHeader {
                        name: "x-signed".into(),
                        value: "yes".into(),
                    }],
                    expires_at_unix_ms: now_unix_ms() + 60_000,
                    ciphertext_bytes: plan_body.len() as u64,
                    sha256: plan_sha.clone(),
                    owner_node_id: "node-1".into(),
                },
            ),
            ("GET", "/signed/object") => {
                assert_eq!(mock.headers.get("x-signed").unwrap(), "yes");
                assert!(!mock.headers.contains_key("authorization"));
                RawResponse {
                    status: 200,
                    headers: vec![("Content-Type".into(), "application/octet-stream".into())],
                    body: plan_body.clone(),
                }
            }
            _ => RawResponse::empty(404),
        },
    )
    .await;
    *base.lock().unwrap() = Some(server.url().to_string());
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let mut received = Vec::new();
    client
        .stream_relay_object(&live_reference(&body), |chunk| {
            received.extend_from_slice(chunk);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(received, body);
}

#[tokio::test]
async fn streamed_objects_reject_truncation_extension_and_a_wrong_digest() {
    for body in [
        b"payloa".to_vec(),
        b"payload-plus".to_vec(),
        b"PAYLOAD".to_vec(),
    ] {
        let served = body.clone();
        let server = RawServer::start(move |_| RawResponse {
            status: 200,
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body: served.clone(),
        })
        .await;
        let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
        let error = client
            .stream_relay_object(&live_reference(b"payload"), |_| Ok(()))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                RelayObjectStreamError::Access(ref error)
                    if error.kind == AccessErrorKind::Protocol
            ),
            "{body:?}"
        );
    }
}

#[tokio::test]
async fn an_expired_reference_is_rejected_before_the_request() {
    let calls = Arc::new(Mutex::new(0u32));
    let observed = calls.clone();
    let server = RawServer::start(move |_| {
        *observed.lock().unwrap() += 1;
        RawResponse {
            status: 200,
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body: b"payload".to_vec(),
        }
    })
    .await;
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let mut reference = live_reference(b"payload");
    reference.expires_at_unix_ms = now_unix_ms() - 1;
    let error = client
        .stream_relay_object(&reference, |_| Ok(()))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RelayObjectStreamError::Access(ref error)
            if error.kind == AccessErrorKind::Protocol
    ));
    assert_eq!(*calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn a_sink_failure_aborts_the_stream_and_is_returned_unchanged() {
    let body = vec![7u8; 2 * 1024 * 1024];
    let served = body.clone();
    let server = RawServer::start(move |_| RawResponse {
        status: 200,
        headers: vec![("Content-Type".into(), "application/octet-stream".into())],
        body: served.clone(),
    })
    .await;
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let error = client
        .stream_relay_object(&live_reference(&body), |_| Err(CoreError::Cancelled))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RelayObjectStreamError::Sink(CoreError::Cancelled)
    ));
}

#[tokio::test]
async fn a_mismatched_plan_is_rejected_before_the_signed_url_for_streaming() {
    let signed_calls = Arc::new(Mutex::new(0u32));
    let observed_signed = signed_calls.clone();
    let base = shared_base();
    let served_base = base.clone();
    let object_id = "b".repeat(32);
    let server = RawServer::start(
        move |mock| match (mock.method.as_str(), mock.path.as_str()) {
            ("GET", path) if path == format!("/v1/relay/objects/{object_id}") => RawResponse::json(
                200,
                &RelayObjectDownloadPlan {
                    url: format!("{}/signed/object", base_url(&served_base)),
                    headers: Vec::new(),
                    expires_at_unix_ms: now_unix_ms() + 60_000,
                    ciphertext_bytes: 8,
                    sha256: crate::util::sha256(b"payload").to_vec(),
                    owner_node_id: "node-1".into(),
                },
            ),
            ("GET", "/signed/object") => {
                *observed_signed.lock().unwrap() += 1;
                RawResponse {
                    status: 200,
                    headers: vec![("Content-Type".into(), "application/octet-stream".into())],
                    body: b"payload".to_vec(),
                }
            }
            _ => RawResponse::empty(404),
        },
    )
    .await;
    *base.lock().unwrap() = Some(server.url().to_string());
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let error = client
        .stream_relay_object(&live_reference(b"payload"), |_| Ok(()))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RelayObjectStreamError::Access(ref error)
            if error.kind == AccessErrorKind::Protocol
    ));
    assert_eq!(*signed_calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn a_failed_fetch_is_terminal_and_never_a_completed_message() {
    let server = MockServer::start(Arc::new(|_| MockResponse {
        status: 410,
        body: br#"{"code":"expired","message":"expired"}"#.to_vec(),
        delay_ms: 0,
    }))
    .await;
    let client = AccessClient::new(server.url(), Some("device-token".into())).unwrap();
    let error = resolve_reference(&client, &live_reference(b"payload"), 1024)
        .await
        .unwrap_err();
    assert_eq!(error.code, Some(ErrorCode::Expired));
}

#[test]
fn signed_headers_accept_the_matching_part_length_and_refuse_unsafe_values() {
    let header = |name: &str, value: &str| RelayObjectHeader {
        name: name.into(),
        value: value.into(),
    };
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let builder = || reqwest::Client::new().put("http://127.0.0.1/object");
    // Access signs the exact part length into the provider grant. The
    // upload already sets it, so the listed value is accepted and skipped.
    assert!(apply_signed_header(builder(), &header("Content-Length", "8"), Some(8)).is_ok());
    assert!(apply_signed_header(builder(), &header("content-length", " 8 "), Some(8)).is_ok());
    // A different length, a non-numeric value, or any length on a bodyless
    // download is refused before a request is sent.
    assert!(apply_signed_header(builder(), &header("Content-Length", "9"), Some(8)).is_err());
    assert!(apply_signed_header(builder(), &header("Content-Length", "eight"), Some(8)).is_err());
    assert!(apply_signed_header(builder(), &header("Content-Length", "0"), None).is_err());
    // WhaleRein credentials and request framing never leave the origin.
    for name in ["Authorization", "Cookie", "Host", "Transfer-Encoding"] {
        assert!(apply_signed_header(builder(), &header(name, "x"), Some(8)).is_err());
    }
    assert!(apply_signed_header(builder(), &header("Content-MD5", "md5"), Some(8)).is_ok());
}

#[test]
fn request_scoped_object_reasons_keep_their_numeric_codes() {
    for (status, code, reason, expected) in [
        (
            409,
            ErrorCode::Conflict,
            "backend_mismatch",
            ErrorCode::Conflict,
        ),
        (
            409,
            ErrorCode::Conflict,
            "contract_mismatch",
            ErrorCode::Conflict,
        ),
        (
            409,
            ErrorCode::Conflict,
            "wrong_owner_path",
            ErrorCode::Conflict,
        ),
        (
            429,
            ErrorCode::RateLimited,
            "quota_exceeded",
            ErrorCode::RateLimited,
        ),
        (
            429,
            ErrorCode::RateLimited,
            "too_many_inflight_objects",
            ErrorCode::RateLimited,
        ),
        (
            429,
            ErrorCode::RateLimited,
            "fence_rate_limited",
            ErrorCode::RateLimited,
        ),
        (
            429,
            ErrorCode::RateLimited,
            "verify_rate_limited",
            ErrorCode::RateLimited,
        ),
        (
            429,
            ErrorCode::RateLimited,
            "admission_limit",
            ErrorCode::RateLimited,
        ),
        (
            503,
            ErrorCode::Unavailable,
            "provider_unavailable",
            ErrorCode::Unavailable,
        ),
        (
            503,
            ErrorCode::Unavailable,
            "storage_pressure",
            ErrorCode::Unavailable,
        ),
        (
            503,
            ErrorCode::Unavailable,
            "verification_pending",
            ErrorCode::Unavailable,
        ),
    ] {
        let error = AccessError {
            kind: AccessErrorKind::Http,
            status: Some(status),
            code: Some(code),
            message: "rejected".into(),
            reason: reason.into(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        };
        assert!(
            error.terminal_authority_reason().is_none(),
            "{reason} must stay request-scoped"
        );
        let mapped = crate::api::CoreError::from(error);
        assert_eq!(mapped.code(), error_code_name(expected), "{reason}");
        assert_eq!(
            mapped.exit_code(),
            crate::api::error_code_exit_code(expected),
            "{reason}"
        );
        assert_eq!(
            mapped.action(),
            crate::api::error_code_action(expected),
            "{reason}"
        );
        assert!(!mapped.device_authorization_lost(), "{reason}");
    }
}

#[test]
fn authority_reasons_remain_the_only_terminal_closure() {
    for reason in TERMINAL_AUTHORITY_REASONS {
        let (status, code) = if reason == "authority_unavailable" {
            (503, ErrorCode::Unavailable)
        } else {
            (403, ErrorCode::Forbidden)
        };
        let error = AccessError {
            kind: AccessErrorKind::Http,
            status: Some(status),
            code: Some(code),
            message: "denied".into(),
            reason: reason.into(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        };
        assert_eq!(error.terminal_authority_reason(), Some(reason));
        let mapped = crate::api::CoreError::from(error);
        assert!(
            matches!(&mapped, crate::api::CoreError::AuthorityClosed(actual) if actual == reason),
            "{reason} mapped to {mapped:?}"
        );
        assert_eq!(mapped.exit_code(), 4, "{reason}");
        assert_eq!(mapped.action(), "reauth", "{reason}");
    }
    // A request-scoped reason on an otherwise forbidden response is not an
    // authority closure; only the documented terminal reasons are.
    let error = AccessError {
        kind: AccessErrorKind::Http,
        status: Some(403),
        code: Some(ErrorCode::Forbidden),
        message: "denied".into(),
        reason: "wrong_owner_path".into(),
        meter: None,
        reset_at: None,
        retry_after_ms: None,
    };
    assert!(error.terminal_authority_reason().is_none());
    let mapped = crate::api::CoreError::from(error);
    assert_eq!(mapped.code(), "forbidden");
    assert!(!matches!(mapped, crate::api::CoreError::AuthorityClosed(_)));
}
