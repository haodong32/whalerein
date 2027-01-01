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
