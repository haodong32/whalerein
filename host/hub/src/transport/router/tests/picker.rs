//! Phase 2 picker surfaces: remote filesystem queries, composer command
//! catalogs and `SendMessage` attachment staging.
//!
//! The fixtures here are real temporary directories and a throwaway loopback
//! Access relay, so the tests exercise the exact filesystem, crypto and cleanup
//! rules the production Host uses.

use super::*;

use super::super::{home_path_string, MAX_SEARCH_QUERY_BYTES};

use crate::synthetic::{session, SyntheticInstanceSpec};
use crate::{ComposerCommand, ComposerCommandKind, TurnInput};

async fn create_directory_payload(
    router: &HostRouter,
    device: &mut Device,
    request: &str,
    parent: &str,
    name: &str,
) -> HostResult {
    query_host(
        router,
        device,
        request,
        request_payload(request_payload::Payload::CreateDirectory(
            whalerein_proto::CreateDirectory {
                parent_path: parent.into(),
                name: name.into(),
            },
        )),
    )
    .await
}

fn request_payload(payload: request_payload::Payload) -> RequestPayload {
    RequestPayload {
        payload: Some(payload),
    }
}

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

async fn attach_picker_source(
    hub: &crate::Hub,
    registration: &str,
    commands: Option<Vec<ComposerCommand>>,
) -> (Arc<SyntheticAdapter>, String) {
    let mut spec = SyntheticInstanceSpec::new(
        registration,
        registration,
        registration,
        crate::StoreKind::Isolated,
    )
    .with_send()
    .with_session(session("native-1", "Session one", true, true, None));
    if let Some(commands) = commands {
        spec = spec.with_composer_commands(commands);
    }
    let adapter = Arc::new(SyntheticAdapter::new(vec![spec]));
    hub.register_adapter(adapter.clone()).unwrap();
    let candidate = adapter.candidate(registration).unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    (adapter, instance.public_id)
}

// ---------------------------------------------------------------------------
// Remote filesystem
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_directory_returns_the_contract_shape_and_orders_directories_first() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let dir = tempdir();
    std::fs::create_dir(dir.path().join("Folder")).unwrap();
    std::fs::write(dir.path().join("zeta.txt"), b"hello").unwrap();
    std::fs::write(dir.path().join("photo.PNG"), b"png").unwrap();
    std::fs::write(dir.path().join(".hidden.txt"), b"h").unwrap();

    let response = query(
        &router,
        &mut device,
        "q-picker-list",
        request_payload(request_payload::Payload::ListDirectory(
            whalerein_proto::ListDirectory {
                path: dir.path().to_string_lossy().into_owned(),
                include_hidden: false,
                filter: whalerein_proto::RemoteDirectoryFilter::All as i32,
                limit: 0,
                cursor: None,
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::DirectoryListing(listing)) = response.payload else {
        panic!("expected a directory listing, got {response:?}");
    };
    assert_eq!(
        listing.canonical_path,
        std::fs::canonicalize(dir.path()).unwrap().to_string_lossy()
    );
    assert_eq!(
        listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["Folder", "photo.PNG", "zeta.txt"]
    );
    assert_eq!(
        listing.entries[0].kind,
        whalerein_proto::RemoteEntryKind::Directory as i32
    );
    assert_eq!(
        listing.entries[1].kind,
        whalerein_proto::RemoteEntryKind::Image as i32
    );
    assert_eq!(
        listing.entries[2].kind,
        whalerein_proto::RemoteEntryKind::File as i32
    );
    assert_eq!(listing.entries[2].size_bytes, 5);
    assert_eq!(listing.entries[2].relative_path, "zeta.txt");
    assert!(listing
        .entries
        .iter()
        .all(|entry| !entry.is_hidden && !entry.name.starts_with('.')));
    assert_eq!(listing.total_count, 3);
    assert!(!listing.truncated);

    // Hidden entries are opt-in, and the image filter keeps only images.
    let hidden = query(
        &router,
        &mut device,
        "q-picker-list-hidden",
        request_payload(request_payload::Payload::ListDirectory(
            whalerein_proto::ListDirectory {
                path: dir.path().to_string_lossy().into_owned(),
                include_hidden: true,
                filter: whalerein_proto::RemoteDirectoryFilter::All as i32,
                limit: 0,
                cursor: None,
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::DirectoryListing(hidden)) = hidden.payload else {
        panic!("expected a directory listing");
    };
    assert!(hidden
        .entries
        .iter()
        .any(|entry| entry.name == ".hidden.txt"));
    assert!(
        hidden
            .entries
            .iter()
            .find(|entry| entry.name == ".hidden.txt")
            .unwrap()
            .is_hidden
    );

    let images = query(
        &router,
        &mut device,
        "q-picker-list-images",
        request_payload(request_payload::Payload::ListDirectory(
            whalerein_proto::ListDirectory {
                path: dir.path().to_string_lossy().into_owned(),
                include_hidden: false,
                filter: whalerein_proto::RemoteDirectoryFilter::Images as i32,
                limit: 0,
                cursor: None,
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::DirectoryListing(images)) = images.payload else {
        panic!("expected a directory listing");
    };
    assert_eq!(
        images
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["photo.PNG"]
    );

    // A bounded page reports the full match count and truncation.
    let page = query(
        &router,
        &mut device,
        "q-picker-list-page",
        request_payload(request_payload::Payload::ListDirectory(
            whalerein_proto::ListDirectory {
                path: dir.path().to_string_lossy().into_owned(),
                include_hidden: false,
                filter: whalerein_proto::RemoteDirectoryFilter::All as i32,
                limit: 1,
                cursor: None,
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::DirectoryListing(page)) = page.payload else {
        panic!("expected a directory listing");
    };
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.total_count, 3);
    assert!(page.truncated);
    assert_eq!(page.home_path, home_path_string().unwrap_or_default());
}

#[tokio::test]
async fn list_directory_expands_the_empty_path_to_the_host_home() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let Some(home) = crate::remote_fs::resolve_home() else {
        // A Host without a home directory reports not_found for ""; there is
        // nothing to enumerate.
        return;
    };
    let response = query(
        &router,
        &mut device,
        "q-picker-list-home",
        request_payload(request_payload::Payload::ListDirectory(
            whalerein_proto::ListDirectory {
                path: String::new(),
                ..Default::default()
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::DirectoryListing(listing)) = response.payload else {
        panic!("expected a directory listing");
    };
    assert_eq!(
        listing.canonical_path,
        std::fs::canonicalize(&home).unwrap().to_string_lossy()
    );
}

#[tokio::test]
async fn list_directory_maps_typed_failures_and_requires_a_live_grant() {
    let (hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let missing = query_host(
        &router,
        &mut device,
        "q-picker-list-missing",
        request_payload(request_payload::Payload::ListDirectory(
            whalerein_proto::ListDirectory {
                path: "/definitely/not/a/whalerein/path".into(),
                ..Default::default()
            },
        )),
    )
    .await;
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "{missing:?}"
    );
    let bad_filter = query_host(
        &router,
        &mut device,
        "q-picker-list-filter",
        request_payload(request_payload::Payload::ListDirectory(
            whalerein_proto::ListDirectory {
                path: "/tmp".into(),
                filter: 99,
                ..Default::default()
            },
        )),
    )
    .await;
    assert_eq!(
        bad_filter.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32,
        "{bad_filter:?}"
    );

    // A revoked Device can no longer browse the Host filesystem even though the
    // filesystem itself is readable.
    assert!(hub.revoke_grant(&device.grant_id, "picker-test").unwrap());
    let revoked = query_host(
        &router,
        &mut device,
        "q-picker-list-revoked",
        request_payload(request_payload::Payload::ListDirectory(
            whalerein_proto::ListDirectory {
                path: "/tmp".into(),
                ..Default::default()
            },
        )),
    )
    .await;
    assert_eq!(
        revoked.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32,
        "{revoked:?}"
    );
}

#[tokio::test]
async fn search_workspace_files_is_bounded_and_prunes_build_trees() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let dir = tempdir();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::create_dir_all(dir.path().join("node_modules/report")).unwrap();
    std::fs::write(dir.path().join("report.txt"), b"r").unwrap();
    std::fs::write(dir.path().join("src/report.rs"), b"r").unwrap();
    std::fs::write(dir.path().join("node_modules/report/index.js"), b"r").unwrap();
    std::fs::write(dir.path().join(".hidden-report"), b"r").unwrap();

    let response = query(
        &router,
        &mut device,
        "q-picker-search",
        request_payload(request_payload::Payload::SearchWorkspaceFiles(
            whalerein_proto::SearchWorkspaceFiles {
                root_path: dir.path().to_string_lossy().into_owned(),
                query: "report".into(),
                limit: 0,
                include_hidden: false,
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::WorkspaceSearchResult(result)) = response.payload else {
        panic!("expected a workspace search result, got {response:?}");
    };
    assert_eq!(
        result.canonical_root,
        std::fs::canonicalize(dir.path()).unwrap().to_string_lossy()
    );
    let paths: Vec<&str> = result
        .entries
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect();
    assert_eq!(paths, ["report.txt", "src/report.rs"]);
    assert!(!result.truncated);

    let limited = query(
        &router,
        &mut device,
        "q-picker-search-page",
        request_payload(request_payload::Payload::SearchWorkspaceFiles(
            whalerein_proto::SearchWorkspaceFiles {
                root_path: dir.path().to_string_lossy().into_owned(),
                query: "report".into(),
                limit: 1,
                include_hidden: false,
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::WorkspaceSearchResult(limited)) = limited.payload else {
        panic!("expected a workspace search result");
    };
    assert_eq!(limited.entries.len(), 1);
    assert!(limited.truncated);

    // An unavailable root is typed; an oversized query is a deterministic
    // invalid_argument and never reaches the filesystem.
    let missing = query_host(
        &router,
        &mut device,
        "q-picker-search-missing",
        request_payload(request_payload::Payload::SearchWorkspaceFiles(
            whalerein_proto::SearchWorkspaceFiles {
                root_path: "/definitely/not/a/whalerein/root".into(),
                query: "x".into(),
                ..Default::default()
            },
        )),
    )
    .await;
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "{missing:?}"
    );
    let long_query = query_host(
        &router,
        &mut device,
        "q-picker-search-long",
        request_payload(request_payload::Payload::SearchWorkspaceFiles(
            whalerein_proto::SearchWorkspaceFiles {
                root_path: dir.path().to_string_lossy().into_owned(),
                query: "x".repeat(MAX_SEARCH_QUERY_BYTES + 1),
                ..Default::default()
            },
        )),
    )
    .await;
    assert_eq!(
        long_query.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32,
        "{long_query:?}"
    );
}

#[tokio::test]
async fn create_directory_creates_one_segment_and_maps_conflicts() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let dir = tempdir();
    let parent = dir.path().to_string_lossy().into_owned();
    let created = create_directory_payload(
        &router,
        &mut device,
        "q-picker-mkdir",
        &parent,
        "new-folder",
    )
    .await;
    assert_eq!(created.error_code, 0, "{created:?}");
    let result = query(
        &router,
        &mut device,
        "q-picker-mkdir-2",
        request_payload(request_payload::Payload::CreateDirectory(
            whalerein_proto::CreateDirectory {
                parent_path: parent.clone(),
                name: "second-folder".into(),
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::CreateDirectoryResult(result)) = result.payload else {
        panic!("expected a create-directory result");
    };
    assert_eq!(
        result.canonical_path,
        std::fs::canonicalize(dir.path().join("second-folder"))
            .unwrap()
            .to_string_lossy()
    );
    assert!(dir.path().join("new-folder").is_dir());

    let conflict = create_directory_payload(
        &router,
        &mut device,
        "q-picker-mkdir-conflict",
        &parent,
        "new-folder",
    )
    .await;
    assert_eq!(
        conflict.error_code,
        whalerein_proto::ErrorCode::Conflict as i32,
        "{conflict:?}"
    );
    for (index, invalid) in ["", ".", "..", "a/b", "a\\b", "trailing.", "nul\0name"]
        .into_iter()
        .enumerate()
    {
        let rejected = create_directory_payload(
            &router,
            &mut device,
            &format!("q-picker-mkdir-bad-{index}"),
            &parent,
            invalid,
        )
        .await;
        assert_eq!(
            rejected.error_code,
            whalerein_proto::ErrorCode::InvalidArgument as i32,
            "{invalid:?}: {rejected:?}"
        );
    }
}

#[tokio::test]
async fn remote_fs_reads_need_read_right_and_mkdir_needs_command_right() {
    let (hub, _router, _device) = fixture().await;
    let read_only = DeviceId::parse("picker-read-only").unwrap();
    hub.admit_cloud_device(
        &read_only,
        crate::PublicKeyRef::from_public_key(b"picker-reader"),
        Rights {
            read: true,
            ..Rights::NONE
        },
    )
    .unwrap();
    assert!(hub
        .authorize_host_operation(&read_only, crate::types::Right::Read)
        .is_ok());
    assert!(matches!(
        hub.authorize_host_operation(&read_only, crate::types::Right::Command),
        Err(crate::HubError::RightDenied)
    ));
    // The send attachment pre-check requires the command right as well, before
    // it ever looks a session up.
    assert!(matches!(
        hub.session_target_for_send(&read_only, "0123456789abcdef0123456789abcdef"),
        Err(crate::HubError::RightDenied)
    ));
}

#[tokio::test]
async fn send_with_attachments_for_an_unknown_session_is_not_found() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let missing = query_host(
        &router,
        &mut device,
        "q-picker-send-missing-session",
        send_payload(
            "0123456789abcdef0123456789abcdef",
            "hello",
            Vec::new(),
            vec![whalerein_proto::FileInput {
                media_type: "text/plain".into(),
                name: "notes.txt".into(),
                data: b"x".to_vec(),
            }],
            Vec::new(),
        ),
    )
    .await;
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "{missing:?}"
    );
}

#[tokio::test]
async fn first_router_for_a_state_directory_sweeps_previous_session_staging() {
    // No router exists for this state directory yet in this process, which is
    // the same shape as a real process start on a data directory a crashed
    // Host left behind.
    let dir = tempfile::tempdir().unwrap();
    let hub = crate::Hub::open_with_limits(
        crate::HubConfig::new(dir.path().join("hub")),
        crate::IsolationConfig::default(),
    )
    .unwrap();
    let root = crate::transport::staging::staging_root(&hub.config().state_dir);
    let session_dir = root.join("0123456789abcdef0123456789abcdef");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join("leftover.txt"), b"x").unwrap();
    let _router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    assert!(
        !session_dir.exists(),
        "a new process must remove files staged by the previous one"
    );
}

#[tokio::test]
async fn a_reconfigured_router_keeps_live_session_staging() {
    // The desktop rebuilds the transport in place (mode switch, enrollment or
    // route migration) while the Hub process and its state lock stay alive. A
    // send that already staged its attachment must survive that rebuild.
    let (hub, _router, _device) = fixture().await;
    let staged = crate::transport::staging::stage_bytes(
        &hub.config().state_dir,
        "0123456789abcdef0123456789abcdef",
        "live.txt",
        "text/plain",
        b"x",
    )
    .unwrap();
    let _rebuilt = HostRouter::new(hub.clone(), "host-2", HostIdentity::generate());
    assert!(
        std::path::Path::new(&staged.path).exists(),
        "reconfiguring the relay must not delete a live send's staged attachment"
    );
}

// ---------------------------------------------------------------------------
// Composer commands
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_composer_commands_serves_the_source_catalog_and_capability() {
    let (hub, router, mut device) = fixture().await;
    let (_adapter, agent_id) = attach_picker_source(
        &hub,
        "composer",
        Some(vec![
            ComposerCommand {
                id: "command-compact".into(),
                trigger_name: "compact".into(),
                description: "Compact the conversation".into(),
                kind: ComposerCommandKind::Command,
                instant: true,
            },
            ComposerCommand {
                id: "skill-review".into(),
                trigger_name: "review".into(),
                description: "Review the change".into(),
                kind: ComposerCommandKind::Skill,
                instant: false,
            },
        ]),
    )
    .await;
    establish(&router, &mut device).await;
    let capabilities = query(
        &router,
        &mut device,
        "q-picker-capabilities",
        request_payload(request_payload::Payload::GetHostCapabilities(
            whalerein_proto::GetHostCapabilities {
                agent_id: agent_id.clone(),
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::HostCapabilities(capabilities)) = capabilities.payload
    else {
        panic!("expected host capabilities");
    };
    assert!(capabilities.composer_commands);
    assert!(capabilities.remote_fs_browse);
    assert!(capabilities.remote_fs_mkdir);
    assert!(capabilities.file_attachments);

    let response = query(
        &router,
        &mut device,
        "q-picker-commands",
        request_payload(request_payload::Payload::ListComposerCommands(
            whalerein_proto::ListComposerCommands {
                agent_id: agent_id.clone(),
                session_id: String::new(),
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::ComposerCommandCatalog(catalog)) = response.payload else {
        panic!("expected a composer catalog, got {response:?}");
    };
    assert_eq!(catalog.entries.len(), 2);
    assert_eq!(catalog.entries[0].id, "command-compact");
    assert_eq!(catalog.entries[0].trigger_name, "compact");
    assert_eq!(
        catalog.entries[0].kind,
        whalerein_proto::ComposerCommandKind::Command as i32
    );
    assert!(catalog.entries[0].instant);
    assert_eq!(
        catalog.entries[1].kind,
        whalerein_proto::ComposerCommandKind::Skill as i32
    );
    assert!(!catalog.entries[1].instant);

    // A session-scoped catalog resolves the alias and still serves the same
    // instance-wide entries.
    let session_id = only_session(&router, &mut device).await;
    let scoped = query(
        &router,
        &mut device,
        "q-picker-commands-scoped",
        request_payload(request_payload::Payload::ListComposerCommands(
            whalerein_proto::ListComposerCommands {
                agent_id: agent_id.clone(),
                session_id,
            },
        )),
    )
    .await;
    assert!(matches!(
        scoped.payload,
        Some(response_payload::Payload::ComposerCommandCatalog(_))
    ));

    // Agent-scoped errors keep the ListModels taxonomy.
    let empty = query_host(
        &router,
        &mut device,
        "q-picker-commands-empty",
        request_payload(request_payload::Payload::ListComposerCommands(
            whalerein_proto::ListComposerCommands {
                agent_id: String::new(),
                session_id: String::new(),
            },
        )),
    )
    .await;
    assert_eq!(
        empty.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32,
        "{empty:?}"
    );
    let unknown = query_host(
        &router,
        &mut device,
        "q-picker-commands-unknown",
        request_payload(request_payload::Payload::ListComposerCommands(
            whalerein_proto::ListComposerCommands {
                agent_id: "unknown-agent".into(),
                session_id: String::new(),
            },
        )),
    )
    .await;
    assert_eq!(
        unknown.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "{unknown:?}"
    );
}

#[tokio::test]
async fn composer_catalog_rejects_a_session_owned_by_another_agent() {
    let (hub, router, mut device) = fixture().await;
    // One product adapter serving two checked Agents.
    let adapter = Arc::new(SyntheticAdapter::new(vec![
        SyntheticInstanceSpec::new("composer-a", "A", "ep-a", crate::StoreKind::Isolated)
            .with_send()
            .with_session(session("native-a", "A session", true, true, None))
            .with_composer_commands(Vec::new()),
        SyntheticInstanceSpec::new("composer-b", "B", "ep-b", crate::StoreKind::Isolated)
            .with_send()
            .with_session(session("native-b", "B session", true, true, None))
            .with_composer_commands(Vec::new()),
    ]));
    hub.register_adapter(adapter.clone()).unwrap();
    let mut agents = Vec::new();
    for registration in ["composer-a", "composer-b"] {
        let candidate = adapter.candidate(registration).unwrap();
        let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        hub.set_checked(&instance.public_id, true).unwrap();
        hub.refresh_inventory(&instance.public_id).await.unwrap();
        agents.push(instance.public_id);
    }
    establish(&router, &mut device).await;
    let first_agent = agents[0].clone();
    let second_agent = agents[1].clone();
    let owner = DeviceId::parse(PHONE).unwrap();
    let first_session = crate::Hub::sessions(&hub, &owner, &first_agent)
        .unwrap()
        .sessions
        .first()
        .expect("first agent session")
        .session_id
        .to_string();
    let mismatched = query_host(
        &router,
        &mut device,
        "q-picker-commands-cross-agent",
        request_payload(request_payload::Payload::ListComposerCommands(
            whalerein_proto::ListComposerCommands {
                agent_id: second_agent,
                session_id: first_session.clone(),
            },
        )),
    )
    .await;
    assert_eq!(
        mismatched.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32,
        "{mismatched:?}"
    );
    // The owning Agent serves the same request.
    let owned = query(
        &router,
        &mut device,
        "q-picker-commands-own-agent",
        request_payload(request_payload::Payload::ListComposerCommands(
            whalerein_proto::ListComposerCommands {
                agent_id: first_agent,
                session_id: first_session,
            },
        )),
    )
    .await;
    assert!(matches!(
        owned.payload,
        Some(response_payload::Payload::ComposerCommandCatalog(_))
    ));
}

#[tokio::test]
async fn composer_commands_are_unsupported_without_source_support() {
    let (hub, router, mut device) = fixture().await;
    let (_adapter, agent_id) = attach_picker_source(&hub, "no-composer", None).await;
    establish(&router, &mut device).await;
    let capabilities = query(
        &router,
        &mut device,
        "q-picker-capabilities-none",
        request_payload(request_payload::Payload::GetHostCapabilities(
            whalerein_proto::GetHostCapabilities {
                agent_id: agent_id.clone(),
            },
        )),
    )
    .await;
    let Some(response_payload::Payload::HostCapabilities(capabilities)) = capabilities.payload
    else {
        panic!("expected host capabilities");
    };
    assert!(
        !capabilities.composer_commands,
        "a source without a catalog must not be advertised"
    );

    let unsupported = query_host(
        &router,
        &mut device,
        "q-picker-commands-unsupported",
        request_payload(request_payload::Payload::ListComposerCommands(
            whalerein_proto::ListComposerCommands {
                agent_id,
                session_id: String::new(),
            },
        )),
    )
    .await;
    assert_eq!(
        unsupported.error_code,
        whalerein_proto::ErrorCode::UnsupportedCapability as i32,
        "{unsupported:?}"
    );
}

// ---------------------------------------------------------------------------
// SendMessage attachments
// ---------------------------------------------------------------------------

/// Serve exactly one Access relay object GET over loopback.
async fn serve_relay_object(
    status: u16,
    ciphertext: Vec<u8>,
) -> (
    crate::transport::access::AccessClient,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let _ = read_http_request(&mut stream).await;
        let header = format!(
            "HTTP/1.1 {status} {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            if status == 200 { "OK" } else { "Not Found" },
            ciphertext.len()
        );
        if stream.write_all(header.as_bytes()).await.is_ok() && status == 200 {
            let _ = stream.write_all(&ciphertext).await;
        }
        let _ = stream.shutdown().await;
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        server,
    )
}

/// Seal one plaintext exactly like Core does and build the wire reference.
fn sealed_upload(
    plaintext: &[u8],
    name: &str,
    media_type: &str,
) -> (whalerein_proto::UploadedFileRef, Vec<u8>) {
    use sha2::Digest as _;
    let key = [7u8; 32];
    let (nonce, ciphertext) =
        whalerein_crypto::seal_local(&key, b"whalerein/upload/v1", plaintext).unwrap();
    let uploaded = whalerein_proto::UploadedFileRef {
        object: Some(whalerein_proto::AttachmentObject {
            object: Some(whalerein_proto::PayloadReference {
                object_id: "0123456789abcdef0123456789abcdef".into(),
                owner_node_id: "access".into(),
                ciphertext_bytes: ciphertext.len() as u64,
                sha256: sha2::Sha256::digest(&ciphertext).to_vec(),
                expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
                purpose: whalerein_proto::PayloadPurpose::AttachmentPart as i32,
            }),
            key: key.to_vec(),
            nonce: nonce.to_vec(),
            plaintext_sha256: sha2::Sha256::digest(plaintext).to_vec(),
            plaintext_bytes: plaintext.len() as u64,
        }),
        media_type: media_type.into(),
        name: name.into(),
    };
    (uploaded, ciphertext)
}

fn send_payload(
    session: &str,
    text: &str,
    uploaded_files: Vec<whalerein_proto::UploadedFileRef>,
    inline_files: Vec<whalerein_proto::FileInput>,
    remote_refs: Vec<whalerein_proto::RemoteFileRef>,
) -> RequestPayload {
    request_payload(request_payload::Payload::SendMessage(
        whalerein_proto::SendMessage {
            session_id: session.into(),
            text: text.into(),
            delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
            uploaded_files,
            inline_files,
            remote_refs,
            ..Default::default()
        },
    ))
}

fn staged_file_paths(hub: &crate::Hub, session_id: &str) -> Vec<std::path::PathBuf> {
    let directory =
        crate::transport::staging::staging_root(&hub.config().state_dir).join(session_id);
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect()
}

#[tokio::test]
async fn send_stages_inline_files_and_keeps_plain_text_on_deliver() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    // A plain prompt keeps the older `Deliver` input so an adapter that does
    // not understand staged files never sees the richer shape.
    let plain = command_reply(
        &router,
        &mut device,
        "q-picker-send-plain",
        "cmd-picker-send-plain",
        send_payload(&session, "plain", Vec::new(), Vec::new(), Vec::new()),
    )
    .await;
    assert!(matches!(
        plain.payload,
        Some(response_payload::Payload::CommandAccepted(_))
    ));
    assert!(matches!(
        adapter.sent_inputs("picker").as_slice(),
        [TurnInput::Deliver { text, .. }] if text == "plain"
    ));

    let inline = command_reply(
        &router,
        &mut device,
        "q-picker-send-inline",
        "cmd-picker-send-inline",
        send_payload(
            &session,
            "with a file",
            Vec::new(),
            vec![whalerein_proto::FileInput {
                media_type: "text/plain".into(),
                name: "notes.txt".into(),
                data: b"hello inline".to_vec(),
            }],
            Vec::new(),
        ),
    )
    .await;
    assert!(matches!(
        inline.payload,
        Some(response_payload::Payload::CommandAccepted(_))
    ));
    let inputs = adapter.sent_inputs("picker");
    let [_, TurnInput::Content {
        text,
        files,
        remote_refs,
        ..
    }] = inputs.as_slice()
    else {
        panic!("expected one Content prompt, got {inputs:?}");
    };
    assert_eq!(text, "with a file");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "notes.txt");
    assert_eq!(files[0].media_type, "text/plain");
    assert!(remote_refs.is_empty());
    let staged = std::path::PathBuf::from(&files[0].path);
    assert!(staged.starts_with(
        crate::transport::staging::staging_root(&hub.config().state_dir).join(&session)
    ));
    assert_eq!(std::fs::read(&staged).unwrap(), b"hello inline");
    assert!(staged
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with("-notes.txt"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn send_decrypts_verifies_and_stages_uploaded_files() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let plaintext = b"uploaded document bytes".to_vec();
    let (uploaded, ciphertext) = sealed_upload(&plaintext, "doc.txt", "text/plain");
    let (access, server) = serve_relay_object(200, ciphertext).await;
    router.set_access(access);
    let response = command_reply(
        &router,
        &mut device,
        "q-picker-send-uploaded",
        "cmd-picker-send-uploaded",
        send_payload(&session, "uploaded", vec![uploaded], Vec::new(), Vec::new()),
    )
    .await;
    assert!(matches!(
        response.payload,
        Some(response_payload::Payload::CommandAccepted(_))
    ));
    let inputs = adapter.sent_inputs("picker");
    let [TurnInput::Content {
        files, remote_refs, ..
    }] = inputs.as_slice()
    else {
        panic!("expected one Content prompt, got {inputs:?}");
    };
    assert!(remote_refs.is_empty());
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "doc.txt");
    assert_eq!(
        std::fs::read(std::path::PathBuf::from(&files[0].path)).unwrap(),
        plaintext
    );
    server.await.unwrap();
    assert_eq!(staged_file_paths(&hub, &session).len(), 1);
}

#[tokio::test]
async fn send_uploaded_files_fail_closed_on_digest_nonce_and_shape_mismatch() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let plaintext = b"bound content".to_vec();

    // Declared plaintext digest that does not match the decrypted bytes.
    let (mut wrong_digest, ciphertext) = sealed_upload(&plaintext, "a.txt", "text/plain");
    let (access, server) = serve_relay_object(200, ciphertext).await;
    router.set_access(access);
    wrong_digest.object.as_mut().unwrap().plaintext_sha256 = vec![0u8; 32];
    let mismatch = query_host(
        &router,
        &mut device,
        "q-picker-send-bad-digest",
        send_payload(&session, "bad", vec![wrong_digest], Vec::new(), Vec::new()),
    )
    .await;
    assert_eq!(
        mismatch.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "{mismatch:?}"
    );
    server.await.unwrap();

    // Wrong nonce: authentication fails instead of panicking.
    let (mut wrong_nonce, ciphertext) = sealed_upload(&plaintext, "b.txt", "text/plain");
    let (access, server) = serve_relay_object(200, ciphertext).await;
    router.set_access(access);
    wrong_nonce.object.as_mut().unwrap().nonce = vec![9u8; 12];
    let nonce_mismatch = query_host(
        &router,
        &mut device,
        "q-picker-send-bad-nonce",
        send_payload(&session, "bad", vec![wrong_nonce], Vec::new(), Vec::new()),
    )
    .await;
    assert_eq!(
        nonce_mismatch.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "{nonce_mismatch:?}"
    );
    server.await.unwrap();

    // Declared length that disagrees with the decrypted plaintext.
    let (mut wrong_length, ciphertext) = sealed_upload(&plaintext, "c.txt", "text/plain");
    let (access, server) = serve_relay_object(200, ciphertext).await;
    router.set_access(access);
    wrong_length.object.as_mut().unwrap().plaintext_bytes += 1;
    let length_mismatch = query_host(
        &router,
        &mut device,
        "q-picker-send-bad-length",
        send_payload(&session, "bad", vec![wrong_length], Vec::new(), Vec::new()),
    )
    .await;
    assert_eq!(
        length_mismatch.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "{length_mismatch:?}"
    );
    server.await.unwrap();

    // Nothing was dispatched and nothing was staged for any rejected send.
    assert_eq!(adapter.execute_count("picker"), 0);
    assert!(staged_file_paths(&hub, &session).is_empty());
}

#[tokio::test]
async fn send_uploaded_files_without_a_relay_or_a_live_object_fail_closed() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let plaintext = b"relay bound".to_vec();

    // Direct/Standalone deployment without an Access relay object store: the
    // attachment cannot travel, so the whole prompt is unsupported.
    let (uploaded, _ciphertext) = sealed_upload(&plaintext, "a.txt", "text/plain");
    let unsupported = query_host(
        &router,
        &mut device,
        "q-picker-send-no-relay",
        send_payload(&session, "n", vec![uploaded], Vec::new(), Vec::new()),
    )
    .await;
    assert_eq!(
        unsupported.error_code,
        whalerein_proto::ErrorCode::UnsupportedCapability as i32,
        "{unsupported:?}"
    );

    // The relay no longer holds the object: a definite not_found, not a silent
    // partial delivery.
    let (uploaded, _ciphertext) = sealed_upload(&plaintext, "b.txt", "text/plain");
    let (access, server) = serve_relay_object(404, Vec::new()).await;
    router.set_access(access);
    let missing = query_host(
        &router,
        &mut device,
        "q-picker-send-missing-object",
        send_payload(&session, "n", vec![uploaded], Vec::new(), Vec::new()),
    )
    .await;
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "{missing:?}"
    );
    server.await.unwrap();
    assert_eq!(adapter.execute_count("picker"), 0);
    assert!(staged_file_paths(&hub, &session).is_empty());
}

#[tokio::test]
async fn send_remote_refs_are_canonicalized_and_vanished_paths_are_not_found() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let dir = tempdir();
    let file = dir.path().join("document.txt");
    std::fs::write(&file, b"body").unwrap();
    let folder = dir.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    // A `./` component proves the Host re-canonicalizes instead of forwarding
    // the client's spelling.
    let uncanonical = format!("{}/./document.txt", dir.path().to_string_lossy());

    let response = command_reply(
        &router,
        &mut device,
        "q-picker-send-refs",
        "cmd-picker-send-refs",
        send_payload(
            &session,
            "refs",
            Vec::new(),
            vec![whalerein_proto::FileInput {
                media_type: "text/plain".into(),
                name: "inline.txt".into(),
                data: b"inline".to_vec(),
            }],
            vec![
                whalerein_proto::RemoteFileRef {
                    path: uncanonical,
                    kind: whalerein_proto::RemoteEntryKind::File as i32,
                },
                whalerein_proto::RemoteFileRef {
                    path: folder.to_string_lossy().into_owned(),
                    kind: whalerein_proto::RemoteEntryKind::Directory as i32,
                },
            ],
        ),
    )
    .await;
    assert!(matches!(
        response.payload,
        Some(response_payload::Payload::CommandAccepted(_))
    ));
    let inputs = adapter.sent_inputs("picker");
    let [TurnInput::Content {
        files, remote_refs, ..
    }] = inputs.as_slice()
    else {
        panic!("expected one Content prompt, got {inputs:?}");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(remote_refs.len(), 2);
    assert_eq!(
        remote_refs[0].path,
        std::fs::canonicalize(&file).unwrap().to_string_lossy()
    );
    assert_eq!(remote_refs[0].kind, crate::RemotePathKind::File);
    assert_eq!(
        remote_refs[1].path,
        std::fs::canonicalize(&folder).unwrap().to_string_lossy()
    );
    assert_eq!(remote_refs[1].kind, crate::RemotePathKind::Directory);

    // A path that vanished between pick and send is a definite not_found and
    // the prompt is not dispatched.
    let vanished = dir.path().join("vanished.txt");
    std::fs::write(&vanished, b"gone").unwrap();
    let vanished_path = vanished.to_string_lossy().into_owned();
    std::fs::remove_file(&vanished).unwrap();
    let missing = query_host(
        &router,
        &mut device,
        "q-picker-send-vanished",
        send_payload(
            &session,
            "gone",
            Vec::new(),
            Vec::new(),
            vec![whalerein_proto::RemoteFileRef {
                path: vanished_path,
                kind: whalerein_proto::RemoteEntryKind::File as i32,
            }],
        ),
    )
    .await;
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "{missing:?}"
    );
    assert_eq!(adapter.execute_count("picker"), 1);
    let _ = hub;
}

#[tokio::test]
async fn session_close_and_ttl_sweep_remove_staged_attachments() {
    let (hub, router, mut device) = fixture().await;
    let _adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let send_inline = || {
        send_payload(
            &session,
            "file",
            Vec::new(),
            vec![whalerein_proto::FileInput {
                media_type: "text/plain".into(),
                name: "notes.txt".into(),
                data: b"staged".to_vec(),
            }],
            Vec::new(),
        )
    };
    command_reply(
        &router,
        &mut device,
        "q-picker-stage-1",
        "cmd-picker-stage-1",
        send_inline(),
    )
    .await;
    let staging_dir =
        crate::transport::staging::staging_root(&hub.config().state_dir).join(&session);
    assert_eq!(staged_file_paths(&hub, &session).len(), 1);

    // Closing (deleting or revoking) the conversation releases its staging
    // directory immediately.
    assert_eq!(router.delete_session_attachments(&session).await, 0);
    assert!(!staging_dir.exists());

    // The periodic sweep reaps a directory that outlived the TTL even when no
    // close event arrived.
    command_reply(
        &router,
        &mut device,
        "q-picker-stage-2",
        "cmd-picker-stage-2",
        send_inline(),
    )
    .await;
    assert!(staging_dir.exists());
    let now = crate::util::now_unix_ms();
    router
        .run_attachment_maintenance_at(now + crate::transport::staging::DEFAULT_TTL_MS + 60_000)
        .await;
    assert!(!staging_dir.exists());
}

#[tokio::test]
async fn retried_send_with_expired_uploaded_file_recovers_journaled_receipt() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let (uploaded, ciphertext) = sealed_upload(b"delivered once", "report.txt", "text/plain");
    // The mock relay server serves the object exactly once (simulating relay
    // object expiry before a client retry arrives).
    let (access, server) = serve_relay_object(200, ciphertext).await;
    router.set_access(access);

    let first = command_reply(
        &router,
        &mut device,
        "q-retry-upload-1",
        "cmd-retry-upload-1",
        send_payload(
            &session,
            "see report",
            vec![uploaded.clone()],
            Vec::new(),
            Vec::new(),
        ),
    )
    .await;
    server.await.unwrap();
    let Some(response_payload::Payload::CommandAccepted(first_accepted)) = first.payload else {
        panic!("expected initial CommandAccepted, got {first:?}");
    };
    assert_eq!(adapter.sent_inputs("picker").len(), 1);

    // Retry the exact same command_id after the relay server is gone: the
    // journal short-circuits before attachment resolution and returns the same
    // receipt without re-delivering to the adapter.
    let retry = command_reply(
        &router,
        &mut device,
        "q-retry-upload-2",
        "cmd-retry-upload-1",
        send_payload(
            &session,
            "see report",
            vec![uploaded.clone()],
            Vec::new(),
            Vec::new(),
        ),
    )
    .await;
    let Some(response_payload::Payload::CommandAccepted(retry_accepted)) = retry.payload else {
        panic!("expected duplicate CommandAccepted, got {retry:?}");
    };
    assert_eq!(retry_accepted.delivery_id, first_accepted.delivery_id);
    assert_eq!(retry_accepted.message_id, first_accepted.message_id);
    assert_eq!(
        adapter.sent_inputs("picker").len(),
        1,
        "retry must not deliver a duplicate prompt"
    );

    // Reusing the same command_id for a different payload must still fail with
    // PayloadDigestMismatch before touching the relay store.
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad_for_kind(
        &device,
        RequestKind::Command,
        "q-retry-upload-3",
        "cmd-retry-upload-1",
        expires,
    );
    let conflict_payload = send_payload(
        &session,
        "different prompt",
        vec![uploaded],
        Vec::new(),
        Vec::new(),
    );
    let frame = device.seal(&aad, &conflict_payload);
    let mut conflict_req = request(
        "q-retry-upload-3",
        RequestKind::Command,
        &device,
        frame.encode_to_vec(),
    );
    conflict_req.command_id = "cmd-retry-upload-1".to_owned();
    conflict_req.expires_at_unix_ms = expires;
    let conflict = router.handle(conflict_req).await.unwrap();
    assert_eq!(
        conflict.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "mismatched retry must conflict, got {conflict:?}"
    );
}

// ---------------------------------------------------------------------------
// legacy attachment-send journal recovery across upgrade
// ---------------------------------------------------------------------------

/// The exact resolved `Deliver` operation an N-1 Hub journaled for one send.
/// Its `operation_digest` is the legacy journal digest this test seeds.
fn bp029_routed_deliver(
    command_id: &str,
    session: &str,
    send: &whalerein_proto::SendMessage,
    resolved: crate::transport::router::send_attachments::ResolvedAttachments,
) -> crate::RoutedOperation {
    crate::RoutedOperation {
        operation_id: command_id.to_owned(),
        protocol_version: crate::CURRENT_PROTOCOL_VERSION,
        target: crate::OperationTarget::Session(
            crate::PublicSessionId::from_hex(session).expect("public session id"),
        ),
        kind: crate::OperationKind::Send,
        payload: crate::OperationPayload::Deliver {
            text: send.text.clone(),
            images: Vec::new(),
            files: resolved.files,
            remote_refs: resolved.remote_refs,
            mode: crate::DeliveryMode::StartIfIdle,
        },
        deadline_ms: 30_000,
    }
}

fn bp029_expected_message_id(first: &crate::OperationReceipt, command_id: &str) -> String {
    first
        .result
        .as_ref()
        .and_then(|value| value.get("message_id"))
        .and_then(|value| value.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| command_id.to_owned())
}

async fn bp029_reply_conflict(
    router: &HostRouter,
    device: &mut Device,
    request_id: &str,
    command_id: &str,
    payload: RequestPayload,
) -> HostResult {
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad_for_kind(
        device,
        RequestKind::Command,
        request_id,
        command_id,
        expires,
    );
    let frame = device.seal(&aad, &payload);
    let mut request = request(
        request_id,
        RequestKind::Command,
        device,
        frame.encode_to_vec(),
    );
    request.command_id = command_id.to_owned();
    request.expires_at_unix_ms = expires;
    router.handle(request).await.unwrap()
}

/// N-1 Hub journaled `operation_digest` over the resolved `Deliver` payload for
/// a file-bearing send. After upgrade, retrying the exact same raw wire command
/// must still recover that committed receipt — even after the uploaded relay
/// object has expired (so no resolution / relay fetch / adapter replay happens).
#[tokio::test]
async fn bp029_legacy_uploaded_send_row_recovers_receipt_without_relay_or_adapter_replay() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let command_id = "cmd-bp029-uploaded-legacy";
    let (uploaded, ciphertext) = sealed_upload(b"legacy once", "legacy.txt", "text/plain");
    // One-shot relay: N-1's resolution consumes the only GET, then the object
    // is gone before the retry. A retry that tries to re-resolve fails.
    let (access, server) = serve_relay_object(200, ciphertext).await;
    router.set_access(access);

    let send = whalerein_proto::SendMessage {
        session_id: session.clone(),
        text: "legacy upload".into(),
        delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
        uploaded_files: vec![uploaded.clone()],
        ..Default::default()
    };
    let resolved = router
        .resolve_send_attachments(&send)
        .await
        .expect("resolve the upload exactly as the N-1 Hub did");
    server.await.unwrap();
    let first = hub
        .dispatch(
            &crate::DeviceId::parse(PHONE).unwrap(),
            bp029_routed_deliver(command_id, &session, &send, resolved),
        )
        .await
        .expect("legacy dispatch delivers once and journals its resolved digest");
    assert_eq!(first.state, crate::ReceiptState::Confirmed);
    let expected_message_id = bp029_expected_message_id(&first, command_id);
    assert_eq!(adapter.sent_inputs("picker").len(), 1);

    let retry = command_reply(
        &router,
        &mut device,
        "q-bp029-uploaded-retry",
        command_id,
        send_payload(
            &session,
            "legacy upload",
            vec![uploaded.clone()],
            Vec::new(),
            Vec::new(),
        ),
    )
    .await;
    let Some(response_payload::Payload::CommandAccepted(accepted)) = retry.payload else {
        panic!(
            "a legacy journaled upload send must recover its receipt after upgrade, got {retry:?}"
        );
    };
    assert_eq!(accepted.delivery_id, command_id);
    assert_eq!(accepted.message_id, expected_message_id);
    assert_eq!(
        adapter.sent_inputs("picker").len(),
        1,
        "recovering the legacy receipt must not deliver a duplicate prompt"
    );

    // A different payload reusing the same command id must still conflict and
    // must not invoke the adapter or touch the expired relay object.
    let conflict = bp029_reply_conflict(
        &router,
        &mut device,
        "q-bp029-uploaded-conflict",
        command_id,
        send_payload(
            &session,
            "different prompt",
            vec![uploaded],
            Vec::new(),
            Vec::new(),
        ),
    )
    .await;
    assert_eq!(
        conflict.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "a different payload reusing the legacy command id must conflict, got {conflict:?}"
    );
    assert_eq!(adapter.sent_inputs("picker").len(), 1);
}

/// Same upgrade recovery for a legacy inline-file send; this also exercises the
/// pre-resolution legacy proof (no relay involved) and the different-payload
/// conflict on a legacy row.
#[tokio::test]
async fn bp029_legacy_inline_send_row_recovers_receipt_and_rejects_a_different_payload() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let command_id = "cmd-bp029-inline-legacy";
    let inline = || whalerein_proto::FileInput {
        media_type: "text/plain".into(),
        name: "legacy-notes.txt".into(),
        data: b"legacy inline bytes".to_vec(),
    };
    let send = whalerein_proto::SendMessage {
        session_id: session.clone(),
        text: "legacy inline".into(),
        delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
        inline_files: vec![inline()],
        ..Default::default()
    };
    let resolved = router
        .resolve_send_attachments(&send)
        .await
        .expect("resolve the inline file exactly as the N-1 Hub did");
    let first = hub
        .dispatch(
            &crate::DeviceId::parse(PHONE).unwrap(),
            bp029_routed_deliver(command_id, &session, &send, resolved),
        )
        .await
        .expect("legacy dispatch delivers once and journals its resolved digest");
    assert_eq!(first.state, crate::ReceiptState::Confirmed);
    let expected_message_id = bp029_expected_message_id(&first, command_id);
    assert_eq!(adapter.sent_inputs("picker").len(), 1);

    let retry = command_reply(
        &router,
        &mut device,
        "q-bp029-inline-retry",
        command_id,
        send_payload(
            &session,
            "legacy inline",
            Vec::new(),
            vec![inline()],
            Vec::new(),
        ),
    )
    .await;
    let Some(response_payload::Payload::CommandAccepted(accepted)) = retry.payload else {
        panic!(
            "a legacy journaled inline send must recover its receipt after upgrade, got {retry:?}"
        );
    };
    assert_eq!(accepted.delivery_id, command_id);
    assert_eq!(accepted.message_id, expected_message_id);
    assert_eq!(
        adapter.sent_inputs("picker").len(),
        1,
        "recovering the legacy receipt must not deliver a duplicate prompt"
    );

    let conflict = bp029_reply_conflict(
        &router,
        &mut device,
        "q-bp029-inline-conflict",
        command_id,
        send_payload(
            &session,
            "different inline prompt",
            Vec::new(),
            vec![inline()],
            Vec::new(),
        ),
    )
    .await;
    assert_eq!(
        conflict.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "a different inline payload reusing the legacy command id must conflict, got {conflict:?}"
    );
    assert_eq!(adapter.sent_inputs("picker").len(), 1);
}

// ---------------------------------------------------------------------------
// multi-file relay sends fetch/decrypt/stage with bounded concurrency
// ---------------------------------------------------------------------------

/// Seal one plaintext under a distinct object id so one send can reference
/// several independent relay objects.
fn bp040_upload(
    object_id: &str,
    plaintext: &[u8],
    name: &str,
) -> (whalerein_proto::UploadedFileRef, Vec<u8>) {
    let (mut uploaded, ciphertext) = sealed_upload(plaintext, name, "text/plain");
    uploaded
        .object
        .as_mut()
        .unwrap()
        .object
        .as_mut()
        .unwrap()
        .object_id = object_id.to_owned();
    (uploaded, ciphertext)
}

fn bp040_object_id(request: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(request);
    let path = text.lines().next()?.split_whitespace().nth(1)?;
    path.strip_prefix("/v1/relay/objects/")
        .map(|id| id.split('?').next().unwrap_or(id).to_owned())
}

struct Bp040Relay {
    task: tokio::task::JoinHandle<()>,
    release: Arc<tokio::sync::watch::Sender<bool>>,
    started: Arc<std::sync::atomic::AtomicUsize>,
    completed: Arc<std::sync::atomic::AtomicUsize>,
    peak: Arc<std::sync::atomic::AtomicUsize>,
}

impl Bp040Relay {
    fn started(&self) -> usize {
        self.started.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn completed(&self) -> usize {
        self.completed.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn peak(&self) -> usize {
        self.peak.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for Bp040Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serve every relay object GET on a loopback Access fake. With `gate_all`,
/// every request is held at the gate until the test releases it, so the number
/// of requests that entered while the gate was closed is the observable
/// in-flight concurrency of the resolver.
async fn bp040_serve_relay(
    objects: std::collections::HashMap<String, Vec<u8>>,
    gate_all: bool,
) -> (crate::transport::access::AccessClient, Bp040Relay) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let objects = Arc::new(objects);
    let (release, _) = tokio::sync::watch::channel(false);
    let release = Arc::new(release);
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let task = tokio::spawn({
        let objects = Arc::clone(&objects);
        let release = Arc::clone(&release);
        let started = Arc::clone(&started);
        let completed = Arc::clone(&completed);
        let in_flight = Arc::clone(&in_flight);
        let peak = Arc::clone(&peak);
        async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let objects = Arc::clone(&objects);
                let release = Arc::clone(&release);
                let started = Arc::clone(&started);
                let completed = Arc::clone(&completed);
                let in_flight = Arc::clone(&in_flight);
                let peak = Arc::clone(&peak);
                tokio::spawn(async move {
                    let request = read_http_request(&mut stream).await;
                    started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let now = in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                    if gate_all {
                        let mut receiver = release.subscribe();
                        let _ = receiver.wait_for(|released| *released).await;
                    }
                    let body = request
                        .as_deref()
                        .and_then(bp040_object_id)
                        .and_then(|id| objects.get(&id).cloned());
                    match body {
                        Some(bytes) => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                bytes.len()
                            );
                            if stream.write_all(header.as_bytes()).await.is_ok() {
                                let _ = stream.write_all(&bytes).await;
                            }
                        }
                        None => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                                )
                                .await;
                        }
                    }
                    let _ = stream.shutdown().await;
                    in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    completed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                });
            }
        }
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        Bp040Relay {
            task,
            release,
            started,
            completed,
            peak,
        },
    )
}

/// Five uploaded files must overlap their signed relay GETs (bounded to four
/// in flight), while the staged prompt files stay in `uploaded_files` order
/// with identical plaintext bytes.
#[tokio::test]
async fn bp040_uploaded_files_fetch_concurrently_bounded_and_in_order() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let plains: Vec<(String, Vec<u8>)> = (0..5)
        .map(|index| {
            (
                format!("file-{index}.txt"),
                format!("payload number {index} ")
                    .repeat(32 + index)
                    .into_bytes(),
            )
        })
        .collect();
    let mut uploads = Vec::new();
    let mut objects = std::collections::HashMap::new();
    for (index, (name, plain)) in plains.iter().enumerate() {
        let object_id = format!("{:032x}", index + 1);
        let (uploaded, ciphertext) = bp040_upload(&object_id, plain, name);
        objects.insert(object_id, ciphertext);
        uploads.push(uploaded);
    }
    let (access, relay) = bp040_serve_relay(objects, true).await;
    router.set_access(access);

    let monitor = async {
        // Wait until either the resolver has reached its concurrency bound or a
        // serial resolver provably stopped after its first held GET.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while relay.started() < 4 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let gated = relay.started();
        // Let any already-scheduled work settle before releasing the gate, so a
        // resolver that exceeded its bound would be visible in `gated`.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let settled_gated = relay.started();
        relay.release.send_replace(true);
        (gated, settled_gated)
    };
    let (response, (gated, settled_gated)) = tokio::join!(
        command_reply(
            &router,
            &mut device,
            "q-bp040-concurrent",
            "cmd-bp040-concurrent",
            send_payload(&session, "multi", uploads, Vec::new(), Vec::new()),
        ),
        monitor,
    );
    assert!(
        matches!(
            response.payload,
            Some(response_payload::Payload::CommandAccepted(_))
        ),
        "the multi-file send must be accepted: {response:?}"
    );
    assert_eq!(
        gated, 4,
        "while the first relay GET is held, a bounded concurrent resolver has \
         four fetches in flight (a serial resolver has only one)"
    );
    assert_eq!(
        settled_gated, 4,
        "the resolver must not exceed its four-fetch bound while the gate is held"
    );
    assert_eq!(
        relay.started(),
        5,
        "every uploaded file is fetched exactly once"
    );
    assert_eq!(relay.completed(), 5);
    assert_eq!(
        relay.peak(),
        4,
        "peak concurrent relay requests are bounded to the configured concurrency"
    );

    let inputs = adapter.sent_inputs("picker");
    let [TurnInput::Content {
        files, remote_refs, ..
    }] = inputs.as_slice()
    else {
        panic!("expected one Content prompt, got {inputs:?}");
    };
    assert!(remote_refs.is_empty());
    assert_eq!(
        files
            .iter()
            .map(|file| file.name.as_str())
            .collect::<Vec<_>>(),
        plains
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        "staged files must stay in uploaded_files order"
    );
    for (file, (name, plain)) in files.iter().zip(&plains) {
        assert_eq!(
            std::fs::read(std::path::PathBuf::from(&file.path)).unwrap(),
            *plain,
            "staged bytes for {name} must match the sealed plaintext"
        );
        assert!(
            std::path::Path::new(&file.path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(&format!("-{name}")),
            "staged file name must preserve the declared display name"
        );
    }
    assert_eq!(staged_file_paths(&hub, &session).len(), 5);
}

/// A digest failure on one part of a concurrent multi-file send must fail the
/// whole prompt closed: no Agent dispatch and no staged files left behind from
/// the parts whose fetch/decrypt/stage already succeeded.
#[tokio::test]
async fn bp040_partial_failed_uploaded_send_cleans_staged_files_and_does_not_dispatch() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let plains: Vec<Vec<u8>> = vec![
        b"first uploaded document".to_vec(),
        b"second uploaded document".to_vec(),
        b"third uploaded document".to_vec(),
    ];
    let mut uploads = Vec::new();
    let mut objects = std::collections::HashMap::new();
    for (index, plain) in plains.iter().enumerate() {
        let object_id = format!("{:032x}", 0x40 + index);
        let (mut uploaded, ciphertext) =
            bp040_upload(&object_id, plain, &format!("doc-{index}.txt"));
        if index == 2 {
            // Valid ciphertext and nonce, but a declared plaintext digest that
            // disagrees with the decrypted bytes.
            uploaded.object.as_mut().unwrap().plaintext_sha256 = vec![0u8; 32];
        }
        objects.insert(object_id, ciphertext);
        uploads.push(uploaded);
    }
    let (access, relay) = bp040_serve_relay(objects, false).await;
    router.set_access(access);
    let result = query_host(
        &router,
        &mut device,
        "q-bp040-partial-fail",
        send_payload(&session, "partial", uploads, Vec::new(), Vec::new()),
    )
    .await;
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "a bad part must reject the send: {result:?}"
    );
    assert_eq!(
        adapter.execute_count("picker"),
        0,
        "no prompt may be dispatched when any part fails"
    );
    assert!(
        staged_file_paths(&hub, &session).is_empty(),
        "parts staged before the failing part must be cleaned up on failure"
    );
    assert_eq!(relay.started(), 3);
    assert_eq!(relay.completed(), 3);
}

// ---------------------------------------------------------------------------
// staged cleanup ownership for concurrent identical attachments
// ---------------------------------------------------------------------------

struct Bp104Relay {
    task: tokio::task::JoinHandle<()>,
    release_bad: Arc<tokio::sync::watch::Sender<bool>>,
    bad_started: Arc<std::sync::atomic::AtomicUsize>,
    completed: Arc<std::sync::atomic::AtomicUsize>,
}

impl Bp104Relay {
    fn bad_started(&self) -> usize {
        self.bad_started.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn completed(&self) -> usize {
        self.completed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for Bp104Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Loopback relay that serves ordinary objects immediately but holds every GET
/// for `held_id` until the test releases it. This lets a failing send block on
/// its last part after it has already staged the shared content-addressed file,
/// while a second send carrying identical bytes/name completes.
async fn bp104_serve_relay(
    objects: std::collections::HashMap<String, Vec<u8>>,
    held_id: String,
) -> (crate::transport::access::AccessClient, Bp104Relay) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let objects = Arc::new(objects);
    let (release_bad, _) = tokio::sync::watch::channel(false);
    let release_bad = Arc::new(release_bad);
    let bad_started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let task = tokio::spawn({
        let objects = Arc::clone(&objects);
        let release_bad = Arc::clone(&release_bad);
        let bad_started = Arc::clone(&bad_started);
        let completed = Arc::clone(&completed);
        let held_id = Arc::new(held_id);
        async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let objects = Arc::clone(&objects);
                let release_bad = Arc::clone(&release_bad);
                let bad_started = Arc::clone(&bad_started);
                let completed = Arc::clone(&completed);
                let held_id = Arc::clone(&held_id);
                tokio::spawn(async move {
                    let request = read_http_request(&mut stream).await;
                    let object_id = request.as_deref().and_then(bp040_object_id);
                    if object_id.as_deref() == Some(held_id.as_str()) {
                        bad_started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let mut receiver = release_bad.subscribe();
                        let _ = receiver.wait_for(|released| *released).await;
                    }
                    let body = object_id.and_then(|id| objects.get(&id).cloned());
                    match body {
                        Some(bytes) => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                bytes.len()
                            );
                            if stream.write_all(header.as_bytes()).await.is_ok() {
                                let _ = stream.write_all(&bytes).await;
                            }
                        }
                        None => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                                )
                                .await;
                        }
                    }
                    let _ = stream.shutdown().await;
                    completed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                });
            }
        }
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        Bp104Relay {
            task,
            release_bad,
            bad_started,
            completed,
        },
    )
}

fn bp104_command_request(
    device: &mut Device,
    request_id: &str,
    command_id: &str,
    payload: RequestPayload,
) -> HostRequest {
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad_for_kind(
        device,
        RequestKind::Command,
        request_id,
        command_id,
        expires,
    );
    let frame = device.seal(&aad, &payload);
    let mut request = request(
        request_id,
        RequestKind::Command,
        device,
        frame.encode_to_vec(),
    );
    request.command_id = command_id.to_string();
    request.expires_at_unix_ms = expires;
    request
}

// ---------------------------------------------------------------------------
// per-request release relay for same-path concurrent owners
// ---------------------------------------------------------------------------

struct Bp135Relay {
    task: tokio::task::JoinHandle<()>,
    release: Arc<tokio::sync::Semaphore>,
    bad_started: Arc<std::sync::atomic::AtomicUsize>,
    completed: Arc<std::sync::atomic::AtomicUsize>,
}

impl Bp135Relay {
    /// Release exactly one held failing-part GET so the two failing sends can
    /// be observed failing one at a time.
    fn release_one(&self) {
        self.release.add_permits(1);
    }
    fn bad_started(&self) -> usize {
        self.bad_started.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn completed(&self) -> usize {
        self.completed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for Bp135Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Loopback relay that serves ordinary objects immediately and holds each GET
/// for `held_id` until the test releases one permit. Unlike `bp104_serve_relay`
/// this lets a test fail one of two blocked sends while the other still owns
/// the shared staged path.
async fn bp135_serve_relay(
    objects: std::collections::HashMap<String, Vec<u8>>,
    held_id: String,
) -> (crate::transport::access::AccessClient, Bp135Relay) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let objects = Arc::new(objects);
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let bad_started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let task = tokio::spawn({
        let objects = Arc::clone(&objects);
        let release = Arc::clone(&release);
        let bad_started = Arc::clone(&bad_started);
        let completed = Arc::clone(&completed);
        let held_id = Arc::new(held_id);
        async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let objects = Arc::clone(&objects);
                let release = Arc::clone(&release);
                let bad_started = Arc::clone(&bad_started);
                let completed = Arc::clone(&completed);
                let held_id = Arc::clone(&held_id);
                tokio::spawn(async move {
                    let request = read_http_request(&mut stream).await;
                    let object_id = request.as_deref().and_then(bp040_object_id);
                    if object_id.as_deref() == Some(held_id.as_str()) {
                        bad_started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        match release.acquire().await {
                            Ok(permit) => permit.forget(),
                            Err(_) => return,
                        }
                    }
                    let body = object_id.and_then(|id| objects.get(&id).cloned());
                    match body {
                        Some(bytes) => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                bytes.len()
                            );
                            if stream.write_all(header.as_bytes()).await.is_ok() {
                                let _ = stream.write_all(&bytes).await;
                            }
                        }
                        None => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                                )
                                .await;
                        }
                    }
                    let _ = stream.shutdown().await;
                    completed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                });
            }
        }
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        Bp135Relay {
            task,
            release,
            bad_started,
            completed,
        },
    )
}

/// Two overlapping sends carry the same bytes and display name in one session,
/// so both resolve to the same content-addressed staged path. Send A stages the
/// shared file and then fails on its second part; send B stages the same path
/// and is accepted/dispatched. A's cleanup must not delete the file B's
/// delivered prompt references.
#[tokio::test]
async fn bp104_failed_identical_send_does_not_delete_a_concurrent_successful_sends_staged_file() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let plain = b"identical attachment bytes for two concurrent sends".to_vec();
    let name = "same-document.txt";
    let shared_id = format!("{:032x}", 0x1041);
    let bad_id = format!("{:032x}", 0x1042);
    let ok_id = format!("{:032x}", 0x1043);
    // Send A: shared file first, then a second part whose declared digest is
    // wrong. Its GET is held so A fails only after both sends have staged.
    let (uploaded_shared, cipher_shared) = bp040_upload(&shared_id, &plain, name);
    let (mut uploaded_bad, cipher_bad) =
        bp040_upload(&bad_id, b"second part that will fail digest", "second.txt");
    uploaded_bad.object.as_mut().unwrap().plaintext_sha256 = vec![0u8; 32];
    // Send B: the same bytes and name as A's first part, under a fresh object.
    let (uploaded_ok, cipher_ok) = bp040_upload(&ok_id, &plain, name);

    let objects = std::collections::HashMap::from([
        (shared_id, cipher_shared),
        (bad_id.clone(), cipher_bad),
        (ok_id, cipher_ok),
    ]);
    let (access, relay) = bp104_serve_relay(objects, bad_id).await;
    router.set_access(access);

    let send_a = bp104_command_request(
        &mut device,
        "q-bp104-fail",
        "cmd-bp104-fail",
        send_payload(
            &session,
            "failing duplicate",
            vec![uploaded_shared, uploaded_bad],
            Vec::new(),
            Vec::new(),
        ),
    );
    let send_b = bp104_command_request(
        &mut device,
        "q-bp104-ok",
        "cmd-bp104-ok",
        send_payload(
            &session,
            "successful send",
            vec![uploaded_ok],
            Vec::new(),
            Vec::new(),
        ),
    );

    let failing = async { router.handle(send_a).await.unwrap() };
    let succeeding = async {
        // Wait until send A has staged the shared file and is blocked on its
        // held failing part.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if relay.bad_started() >= 1 && staged_file_paths(&hub, &session).len() == 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "send A never staged the shared file before its held failing part"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let response = router.handle(send_b).await.unwrap();
        assert_eq!(
            response.status,
            whalerein_proto::OnlineStatus::Succeeded as i32,
            "the identical second send must be accepted: {response:?}"
        );
        // Now let A's failing part complete and A's cleanup run.
        relay.release_bad.send_replace(true);
        response
    };
    let (failed_result, _succeeded_result) = tokio::join!(failing, succeeding);
    assert_eq!(
        failed_result.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "send A must still fail closed on its bad second part: {failed_result:?}"
    );

    let inputs = adapter.sent_inputs("picker");
    let [TurnInput::Content { files, .. }] = inputs.as_slice() else {
        panic!("expected exactly one dispatched prompt from the successful send, got {inputs:?}");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, name);
    let staged_path = std::path::PathBuf::from(&files[0].path);
    assert!(
        staged_path.exists(),
        "the successful send's staged file must survive the concurrent failed resolution: {staged_path:?}"
    );
    assert_eq!(
        std::fs::read(&staged_path).unwrap(),
        plain,
        "the surviving staged file must still hold the identical bytes"
    );
    assert_eq!(
        staged_file_paths(&hub, &session),
        vec![staged_path],
        "the failed duplicate must not remove the file the accepted send references"
    );
    assert_eq!(relay.completed(), 3, "all three relay objects were served");
}

/// When every in-flight owner of a shared content-addressed path fails before
/// dispatch, the last release cleans the file up: ownership tracking must not
/// turn genuine failures into leaked staged files.
///
/// both sends clone the exact same sealed references/ciphertexts (same
/// nonce, ciphertext digest and object ids) so both actually decrypt and stage
/// the same content-addressed path before failing on their held bad part. The
/// test-support owner count proves two owners are active on that one path, then
/// releases the failing parts one at a time: the file must survive the first
/// failure while one owner remains and be removed only when the last fails.
#[tokio::test]
async fn bp104_shared_file_is_cleaned_up_when_every_concurrent_identical_send_fails() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let plain = b"identical bytes whose every sender fails".to_vec();
    let name = "both-fail.txt";
    let shared_id = format!("{:032x}", 0x1044);
    let bad_id = format!("{:032x}", 0x1045);
    let (shared, cipher_shared) = bp040_upload(&shared_id, &plain, name);
    let (mut bad, cipher_bad) = bp040_upload(&bad_id, b"bad second part", "bad.txt");
    bad.object.as_mut().unwrap().plaintext_sha256 = vec![0u8; 32];
    let objects =
        std::collections::HashMap::from([(shared_id, cipher_shared), (bad_id.clone(), cipher_bad)]);
    let (access, relay) = bp135_serve_relay(objects, bad_id).await;
    router.set_access(access);

    // Both sends carry the exact same sealed references (same nonce/ciphertext
    // digest/object ids). Sealing a fresh upload for send B would draw another
    // random nonce, make B fail reference verification before staging, and
    // leave send A as the only owner of the shared path.
    let send_a = bp104_command_request(
        &mut device,
        "q-bp104-both-a",
        "cmd-bp104-both-a",
        send_payload(
            &session,
            "failing one",
            vec![shared.clone(), bad.clone()],
            Vec::new(),
            Vec::new(),
        ),
    );
    let send_b = bp104_command_request(
        &mut device,
        "q-bp104-both-b",
        "cmd-bp104-both-b",
        send_payload(
            &session,
            "failing two",
            vec![shared.clone(), bad.clone()],
            Vec::new(),
            Vec::new(),
        ),
    );

    let finished = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let request_a = router.handle(send_a);
    let request_b = router.handle(send_b);
    let failing_a = {
        let finished = Arc::clone(&finished);
        async move {
            let response = request_a.await.unwrap();
            finished.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            response
        }
    };
    let failing_b = {
        let finished = Arc::clone(&finished);
        async move {
            let response = request_b.await.unwrap();
            finished.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            response
        }
    };
    let releasing = async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        // Wait until BOTH sends have staged the shared path: the owner count
        // (not just the file's existence) proves two resolutions hold it.
        let shared_path = loop {
            let staged = staged_file_paths(&hub, &session);
            if let [path] = staged.as_slice() {
                if crate::transport::staging::staged_path_active_owners(path) == Some(2) {
                    break path.clone();
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "both sends never staged the shared file before their held failing parts: staged={staged:?}, active_owners={:?}",
                staged
                    .first()
                    .and_then(|path| crate::transport::staging::staged_path_active_owners(path))
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert_eq!(
            std::fs::read(&shared_path).unwrap(),
            plain,
            "the shared staged file must hold the identical plaintext both sends resolved"
        );
        assert_eq!(
            relay.bad_started(),
            2,
            "both sends must have reached their held failing part after staging"
        );

        // Fail exactly one send: its cleanup releases one owner while the
        // other send is still blocked on its held failing part.
        relay.release_one();
        loop {
            if finished.load(std::sync::atomic::Ordering::SeqCst) >= 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no failing send completed after its held part was released"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            shared_path.exists(),
            "the shared staged file must remain while one owner is still active after the first failure"
        );
        assert_eq!(
            crate::transport::staging::staged_path_active_owners(&shared_path),
            Some(1),
            "exactly one active owner must remain after the first failing send releases"
        );
        assert_eq!(staged_file_paths(&hub, &session), vec![shared_path.clone()]);
        assert_eq!(std::fs::read(&shared_path).unwrap(), plain);

        // Let the last owner fail too; only now may the shared file be removed.
        relay.release_one();
        shared_path
    };
    let (failed_a, failed_b, shared_path) = tokio::join!(failing_a, failing_b, releasing);
    for failed in [failed_a, failed_b] {
        assert_eq!(
            failed.error_code,
            whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
            "each failing send reports its own digest failure: {failed:?}"
        );
    }
    assert_eq!(adapter.execute_count("picker"), 0);
    assert_eq!(
        crate::transport::staging::staged_path_active_owners(&shared_path),
        None,
        "no active owner may remain after both sends failed"
    );
    assert!(
        staged_file_paths(&hub, &session).is_empty(),
        "once the last in-flight owner fails, the shared staged file is removed"
    );
    assert!(!shared_path.exists());
    assert_eq!(
        relay.bad_started(),
        2,
        "both sends' bad-part GETs were held"
    );
    assert_eq!(relay.completed(), 4);
}

/// A failed duplicate after an earlier successful send must keep the earlier
/// send's pre-existing staged file, even though no in-flight owner shares it.
#[tokio::test]
async fn bp104_failed_duplicate_keeps_an_earlier_successful_sends_staged_file() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "picker").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let plain = b"already accepted document bytes".to_vec();
    let name = "already-accepted.txt";
    let ok_id = format!("{:032x}", 0x1046);
    let shared_id = format!("{:032x}", 0x1047);
    let bad_id = format!("{:032x}", 0x1048);
    let (uploaded_ok, cipher_ok) = bp040_upload(&ok_id, &plain, name);
    let (uploaded_shared, cipher_shared) = bp040_upload(&shared_id, &plain, name);
    let (mut uploaded_bad, cipher_bad) = bp040_upload(&bad_id, b"bad part", "bad.txt");
    uploaded_bad.object.as_mut().unwrap().plaintext_sha256 = vec![0u8; 32];
    let objects = std::collections::HashMap::from([
        (ok_id, cipher_ok),
        (shared_id, cipher_shared),
        (bad_id.clone(), cipher_bad),
    ]);
    let (access, relay) = bp104_serve_relay(objects, bad_id).await;
    router.set_access(access);

    // First send succeeds and its staged file is delivered to the Agent.
    let first = query_host(
        &router,
        &mut device,
        "q-bp104-first-ok",
        send_payload(
            &session,
            "first accepted",
            vec![uploaded_ok],
            Vec::new(),
            Vec::new(),
        ),
    )
    .await;
    assert_eq!(
        first.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "the first send must be accepted: {first:?}"
    );
    let before = staged_file_paths(&hub, &session);
    assert_eq!(before.len(), 1);
    let staged_path = before[0].clone();
    assert_eq!(std::fs::read(&staged_path).unwrap(), plain);

    // A later duplicate carrying the same bytes/name fails on its second part.
    let send_a = bp104_command_request(
        &mut device,
        "q-bp104-later-fail",
        "cmd-bp104-later-fail",
        send_payload(
            &session,
            "failed duplicate",
            vec![uploaded_shared, uploaded_bad],
            Vec::new(),
            Vec::new(),
        ),
    );
    let failing = async { router.handle(send_a).await.unwrap() };
    let releasing = async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while relay.bad_started() < 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the duplicate never reached its held failing part"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        relay.release_bad.send_replace(true);
    };
    let (failed, ()) = tokio::join!(failing, releasing);
    assert_eq!(
        failed.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "the duplicate must fail closed: {failed:?}"
    );
    assert!(
        staged_path.exists(),
        "the earlier accepted send's staged file must survive the failed duplicate"
    );
    assert_eq!(std::fs::read(&staged_path).unwrap(), plain);
    assert_eq!(staged_file_paths(&hub, &session), vec![staged_path]);
    let inputs = adapter.sent_inputs("picker");
    assert_eq!(inputs.len(), 1, "only the accepted send was dispatched");
}
