use super::coverage_tests::Fixture;
use super::*;
use whalerein_core::api::test_support::FakeAttachmentObject;

fn attachment(reference: &str, name: &str, bytes: &[u8]) -> FakeAttachmentObject {
    FakeAttachmentObject::new("session-1", reference, name, bytes.to_vec())
}

async fn run_download(
    fixture: &Fixture,
    reference: &str,
    destination: &std::path::Path,
    extra: &[&str],
) -> CliOutcome {
    let destination = destination.to_str().unwrap();
    let mut args = vec![
        "session",
        "download",
        "session-1",
        reference,
        "--to",
        destination,
        "--host",
        "host-1",
    ];
    args.extend_from_slice(extra);
    fixture.run(&args).await
}

#[test]
fn download_reference_preserves_scope_and_rejects_an_empty_value() {
    let target = SessionKey::new("host-1", "session-1").unwrap();
    let request = download_request(
        &target,
        "attachment-1",
        std::path::PathBuf::from("downloads"),
        true,
        Some("chosen.bin"),
    )
    .unwrap();
    assert_eq!(request.reference.session, target);
    assert_eq!(request.reference.attachment_ref, "attachment-1");
    assert_eq!(request.destination, std::path::PathBuf::from("downloads"));
    assert_eq!(request.file_name.as_deref(), Some("chosen.bin"));
    assert!(request.overwrite);
    let suggested = download_request(
        &target,
        "attachment-2",
        std::path::PathBuf::from("d"),
        false,
        None,
    )
    .unwrap();
    assert!(suggested.file_name.is_none());
    assert!(!suggested.overwrite);
    for empty in ["", " ", "\t"] {
        let error = download_request(&target, empty, std::path::PathBuf::from("d"), false, None)
            .unwrap_err();
        assert_eq!(error.code(), "invalid_argument");
    }
}

#[test]
fn download_limits_follow_the_overall_deadline() {
    assert_eq!(download_limits(None).unwrap(), AttachmentLimits::default());
    let short = download_limits(Some("0.5")).unwrap();
    assert_eq!(short.overall_timeout, Duration::from_millis(500));
    assert_eq!(short.idle_timeout, Duration::from_millis(500));
    assert!(download_limits(Some("0")).is_err());
    assert!(download_limits(Some("-1")).is_err());
    assert!(download_limits(Some("soon")).is_err());
}

#[tokio::test]
async fn download_saves_verified_bytes_and_maps_each_failure_without_partial_files() {
    let f = Fixture::paired().await;
    let directory = f.directory.path().join("downloads");
    std::fs::create_dir(&directory).unwrap();
    f.access
        .host
        .lock()
        .unwrap()
        .put_attachment(attachment("attachment-1", "hello.txt", b"hello"));

    let saved = run_download(&f, "attachment-1", &directory, &[]).await;
    assert_eq!(saved.exit, 0, "{saved:?}");
    let value = saved.to_json();
    let path = directory.join("hello.txt");
    assert_eq!(value["data"]["reference"], "attachment-1");
    assert_eq!(value["data"]["name"], "hello.txt");
    assert_eq!(value["data"]["bytes"], 5);
    assert_eq!(value["data"]["verified"], true);
    assert_eq!(value["data"]["path"], path.to_str().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");
    assert!(saved.human.contains("Verified: yes"));
    assert!(!saved.human.contains("attachment-1"));

    // A collision preserves the existing bytes until --force is explicit.
    std::fs::write(&path, b"preserved").unwrap();
    let collision = run_download(&f, "attachment-1", &directory, &[]).await;
    assert_eq!(collision.exit, 8, "{collision:?}");
    assert_eq!(collision.to_json()["error"]["code"], "conflict");
    assert!(collision.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--force"));
    assert_eq!(std::fs::read(&path).unwrap(), b"preserved");
    let forced = run_download(&f, "attachment-1", &directory, &["--force"]).await;
    assert_eq!(forced.exit, 0, "{forced:?}");
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");

    // An explicit name replaces only the user-selected final component.
    let named = run_download(
        &f,
        "attachment-1",
        &directory,
        &["--name", "renamed.bin", "--force"],
    )
    .await;
    assert_eq!(named.exit, 0, "{named:?}");
    assert_eq!(
        std::fs::read(directory.join("renamed.bin")).unwrap(),
        b"hello"
    );

    // Unsupported and oversize reads fail before any staging file exists.
    f.access.host.lock().unwrap().attachment_unsupported = true;
    let unsupported = run_download(&f, "attachment-1", &directory, &[]).await;
    assert_eq!(unsupported.exit, 9, "{unsupported:?}");
    assert_eq!(
        unsupported.to_json()["error"]["code"],
        "unsupported_capability"
    );
    assert!(unsupported.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("session history"));
    f.access.host.lock().unwrap().attachment_unsupported = false;

    let mut oversized = attachment("attachment-big", "big.bin", b"abcdef");
    oversized.policy.max_total_bytes = 2;
    f.access.host.lock().unwrap().put_attachment(oversized);
    let over = run_download(&f, "attachment-big", &directory, &[]).await;
    assert_eq!(over.exit, 5, "{over:?}");
    assert_eq!(over.to_json()["error"]["code"], "payload_too_large");
    assert!(!directory.join("big.bin").exists());

    // The reference belongs to one session; reuse from another session fails
    // closed with no local write.
    let wrong_scope = f
        .run(&[
            "session",
            "download",
            "session-2",
            "attachment-1",
            "--to",
            directory.to_str().unwrap(),
            "--host",
            "host-1",
        ])
        .await;
    assert_eq!(wrong_scope.exit, 4, "{wrong_scope:?}");
    assert_eq!(wrong_scope.to_json()["error"]["code"], "forbidden");
    assert!(wrong_scope.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("whalerein status"));
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2);

    // A Source-suggested unsafe name is rejected before staging and names --name.
    f.access.host.lock().unwrap().put_attachment(attachment(
        "attachment-unsafe",
        "../escape.txt",
        b"escape",
    ));
    let unsafe_name = run_download(&f, "attachment-unsafe", &directory, &[]).await;
    assert_eq!(unsafe_name.exit, 2, "{unsafe_name:?}");
    assert_eq!(unsafe_name.to_json()["error"]["code"], "invalid_argument");
    assert!(unsafe_name.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--name"));
    assert!(!directory.join("escape.txt").exists());
    assert!(!f.directory.path().join("escape.txt").exists());

    // Missing destination and empty references are local argument failures.
    let missing = run_download(&f, "attachment-1", &f.directory.path().join("missing"), &[]).await;
    assert_eq!(missing.exit, 2, "{missing:?}");
    assert!(missing.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--to <DIR>"));
    let empty = run_download(&f, " ", &directory, &[]).await;
    assert_eq!(empty.exit, 2, "{empty:?}");
    assert_eq!(empty.to_json()["error"]["code"], "invalid_argument");

    // A short overall deadline fails with no completed file.
    f.access.host.lock().unwrap().attachment_open_delay_ms = 500;
    let timed_out = run_download(&f, "attachment-1", &directory, &["--timeout", "0.1"]).await;
    assert_eq!(timed_out.exit, 7, "{timed_out:?}");
    assert_eq!(timed_out.to_json()["error"]["code"], "timeout");
    assert!(timed_out.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("fresh transfer"));
    f.access.host.lock().unwrap().attachment_open_delay_ms = 0;
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");
}

#[tokio::test]
async fn timeout_bounds_the_object_stream_and_leaves_no_partial_file() {
    let f = Fixture::paired().await;
    let directory = f.directory.path().join("downloads");
    std::fs::create_dir(&directory).unwrap();
    {
        let mut host = f.access.host.lock().unwrap();
        host.attachment_streaming = true;
        // The open query is fast; the object stream itself stalls, so only
        // a stream-level deadline can stop it.
        host.attachment_relay_delay_ms = 20_000;
        host.put_attachment(attachment(
            "attachment-slow",
            "slow.bin",
            &vec![7u8; 2 * 1024 * 1024 + 1],
        ));
    }
    let started = std::time::Instant::now();
    let timed_out = run_download(&f, "attachment-slow", &directory, &["--timeout", "0.1"]).await;
    assert_eq!(timed_out.exit, 7, "{timed_out:?}");
    assert_eq!(timed_out.to_json()["error"]["code"], "timeout");
    // The relay stall is 20 s: a generous 10 s bound still proves the 0.1 s
    // stream deadline stopped the download, without failing on a loaded CI host.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the stream deadline must stop the download, took {:?}",
        started.elapsed()
    );
    let names = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(
        !names
            .iter()
            .any(|name| name.starts_with(".whalerein-download-")),
        "staging must be removed: {names:?}"
    );
    assert!(!names.iter().any(|name| name == "slow.bin"), "{names:?}");
}

#[tokio::test]
async fn interrupted_download_cancels_core_and_removes_staging() {
    let f = Fixture::paired().await;
    let directory = f.directory.path().join("downloads");
    std::fs::create_dir(&directory).unwrap();
    f.access
        .host
        .lock()
        .unwrap()
        .put_attachment(attachment("attachment-1", "hello.txt", b"hello"));
    f.access.host.lock().unwrap().attachment_open_delay_ms = 500;

    let cancelled = Box::pin(f.run_with_interrupt(
        &[
            "session",
            "download",
            "session-1",
            "attachment-1",
            "--to",
            directory.to_str().unwrap(),
            "--host",
            "host-1",
        ],
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
        },
    ))
    .await;
    assert_eq!(cancelled.exit, 2, "{cancelled:?}");
    assert_eq!(cancelled.to_json()["error"]["code"], "cancelled");
    assert!(cancelled.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("fresh transfer"));
    assert!(!directory.join("hello.txt").exists());
    assert_eq!(
        std::fs::read_dir(&directory).unwrap().count(),
        0,
        "staging data must be removed"
    );
    assert_eq!(f.access.host.lock().unwrap().relay_object_reads, 0);
}
