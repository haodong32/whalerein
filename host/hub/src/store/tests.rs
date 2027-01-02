use super::migrations::{SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6};
use super::*;
use crate::types::{
    ApprovalRequest, HistoryCursor, InstanceIdentity, NativeSessionId, NativeTurnId,
    PublicSessionId, QuestionOption, QuestionRequest, Rights, ScopeProof, SessionSummary,
    StoreKind,
};
use rusqlite::Connection;
use std::collections::BTreeSet;

#[test]
fn sqlite_contention_and_constraints_keep_their_error_codes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fixture.sqlite");
    let active = Connection::open(&path).unwrap();
    let waiting = Connection::open(&path).unwrap();
    waiting.busy_timeout(std::time::Duration::ZERO).unwrap();
    active
        .execute_batch("CREATE TABLE fixture (id INTEGER PRIMARY KEY); BEGIN IMMEDIATE; INSERT INTO fixture VALUES (1);")
        .unwrap();
    let busy = StoreError::from(
        waiting
            .execute("INSERT INTO fixture VALUES (2)", [])
            .unwrap_err(),
    );
    assert!(busy.is_busy());
    assert!(matches!(
        busy,
        StoreError::Sqlite(error)
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
    ));
    active.execute_batch("COMMIT;").unwrap();
    let duplicate = StoreError::from(
        waiting
            .execute("INSERT INTO fixture VALUES (1)", [])
            .unwrap_err(),
    );
    assert!(!duplicate.is_busy());
    assert!(matches!(
        duplicate,
        StoreError::Sqlite(error)
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
    ));
}

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = Store::open(&dir.path().join("hub.sqlite")).expect("open store");
    (dir, store)
}

#[cfg(unix)]
#[test]
fn state_directory_and_database_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("temp dir");
    let directory = root.path().join("hub-state");
    let path = directory.join("hub.sqlite");
    let store = Store::open(&path).expect("open store");
    assert_eq!(
        std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(store);
    let wal = super::sqlite_sidecar(&path, "-wal");
    if wal.exists() {
        assert_eq!(
            std::fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

fn authority() -> &'static str {
    "cloud:acct:ws"
}

fn session(native: &str) -> SessionSummary {
    SessionSummary {
        native_id: NativeSessionId(native.to_string()),
        title: "Test".to_string(),
        cwd: Some("/tmp/work".to_string()),
        updated_at_unix_ms: 10,
        scope: ScopeProof {
            store_id: None,
            proved_membership: true,
            evidence: "test".to_string(),
        },
        verified_target: true,
        running: false,
        queued_prompts: 0,
        archived: false,
        needs_confirmation: false,
    }
}

fn instance(store: &Store) -> String {
    let identity = InstanceIdentity {
        product_key: "synthetic".to_string(),
        registration: "reg-1".to_string(),
        incarnation: "inc-1".to_string(),
        label: "Instance".to_string(),
        store: StoreKind::Isolated,
    };
    store
        .insert_instance(
            authority(),
            &identity,
            "public-instance",
            "fingerprint",
            &BTreeSet::new(),
            Availability::Online,
        )
        .expect("insert instance");
    "public-instance".to_string()
}

fn legacy_database(path: &std::path::Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    for version in [
        SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6,
    ] {
        conn.execute_batch(version).unwrap();
    }
    conn.pragma_update(None, "user_version", 6).unwrap();
    conn.execute_batch(
        "INSERT INTO instances (authority, public_id, registration, product_key, incarnation,
            label, endpoint_fingerprint, store_kind, store_opt_in, capabilities, availability,
            checked, visibility_generation, created_at, updated_at)
         VALUES ('standalone:local', 'old-1', 'registration-1', 'dsh', 'process',
            '', 'address-1', 'isolated', 0, '[]', 'online', 1, 1, 1, 2),
            ('standalone:local', 'old-2', 'registration-2', 'dsh', 'process',
            'DSH · default · 8af5de31', 'address-2', 'isolated', 0, '[]', 'offline', 0, 1, 3, 4);
         INSERT INTO grants (authority, grant_id, device_id, mode, public_key, rights, created_at)
         VALUES ('standalone:local', 'read-only', 'synthetic-test-device', 'standalone', 'public',
            1, 1);",
    )
    .unwrap();
    conn
}

#[test]
fn agent_schema_migration_preserves_ids_names_and_restricted_grant() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.sqlite");
    drop(legacy_database(&path));
    let store = Store::open(&path).unwrap();
    let rows = store.instances("standalone:local").unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].public_id, "old-1");
    assert_eq!(rows[0].label, "DSH · default");
    assert!(rows[0].checked);
    assert_eq!(rows[1].label, "DSH · default (2)");
    assert_eq!(rows[0].availability, Availability::Offline);
    let conn = store.lock();
    let rights: i64 = conn
        .query_row(
            "SELECT rights FROM grants WHERE grant_id = 'read-only'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rights, 1);
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = 'instances'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
    let columns: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('agents')")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for name in [
        "authority_id",
        "agent_id",
        "product",
        "agent_key",
        "name",
        "profile",
        "locator",
        "current_instance_id",
        "current_endpoint",
        "started_at",
        "last_seen_at",
        "state",
        "created_at",
    ] {
        assert!(
            columns.iter().any(|column| column == name),
            "missing {name}"
        );
    }
    for column in ["agent_id", "agent_key", "name"] {
        assert!(conn.execute(
            &format!("UPDATE agents SET {column} = (SELECT {column} FROM agents WHERE agent_id = 'old-1')
                      WHERE agent_id = 'old-2'"), []
        ).is_err(), "{column} uniqueness was not enforced");
    }
    drop(conn);
    drop(store);
    let backup = std::path::PathBuf::from(format!("{}.pre-agent-identity", path.display()));
    let backup =
        Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        backup
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        6
    );
    assert_eq!(
        Store::open(&path).unwrap().schema_version().unwrap(),
        SCHEMA_VERSION
    );
}

#[tokio::test]
async fn migrated_agent_adopts_a_verified_key_once_and_keeps_the_session_alias() {
    use crate::{AgentAdapter, StoreKind, SyntheticAdapter, SyntheticInstanceSpec};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.sqlite");
    let legacy = legacy_database(&path);
    legacy
        .execute_batch(
            "INSERT INTO sessions (authority, public_id, registration, incarnation, native_id,
            title, active, stale, scope_proved, verified_target, generation, updated_at, created_at)
         VALUES ('standalone:local', 'known-session-id', 'registration-1', 'old-process',
            'local-session', 'Existing session', 1, 0, 1, 1, 1, 2, 1);",
        )
        .unwrap();
    drop(legacy);

    let store = Store::open(&path).unwrap();
    let authority = "standalone:local";
    let saved = store
        .session_by_public(authority, "known-session-id")
        .unwrap()
        .unwrap();
    assert_eq!(saved.agent_id, "old-1");
    assert!(saved.stale);
    let adapter = SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "registration-1",
        "Fixture",
        "active-endpoint",
        StoreKind::Isolated,
    )]);
    let mut candidate = adapter.candidate("registration-1").unwrap();
    candidate.product = "dsh".into();
    candidate.agent_key = "durable-profile-key".into();
    candidate.profile = "web".into();
    let mut attached = adapter.attach(&candidate).await.unwrap();
    attached.identity.product_key = "dsh".into();

    let adopted = store
        .resolve_agent(authority, "DSH", &candidate, &attached)
        .unwrap();
    assert_eq!(adopted.public_id, "old-1");
    assert!(adopted.checked);
    assert_eq!(adopted.label, "DSH · default");
    assert_eq!(adopted.profile, "web");
    assert!(store
        .agent_by_key(authority, "dsh", "legacy:registration-1")
        .unwrap()
        .is_none());
    let adopted = store
        .transition_agent(
            authority,
            &adopted,
            Some((&attached, &candidate.endpoint)),
            Availability::Online,
        )
        .unwrap();
    let previous = store
        .session_by_public(authority, &saved.public_id)
        .unwrap()
        .unwrap();
    assert!(
        !previous.active,
        "reattachment invalidates stale membership"
    );
    assert!(store
        .replace_instance_inventory(
            authority,
            &adopted.registration,
            adopted.visibility_generation,
            &adopted.incarnation,
            &[session("local-session")],
        )
        .unwrap());
    let restored = store
        .session_by_public(authority, &saved.public_id)
        .unwrap()
        .unwrap();
    assert!(restored.active);
    assert_eq!(restored.agent_id, adopted.public_id);

    // The per-launch registration is never considered again after the
    // durable identity was adopted.
    candidate.agent_key = "another-profile-key".into();
    let different = store
        .resolve_agent(authority, "DSH", &candidate, &attached)
        .unwrap();
    assert_ne!(different.public_id, adopted.public_id);
    assert!(!different.checked);
    let other = store
        .resolve_agent("standalone:other", "DSH", &candidate, &attached)
        .unwrap();
    assert_ne!(other.public_id, different.public_id);
    assert_eq!(other.label, different.label);
}

#[test]
fn agent_schema_migration_rolls_back_and_rejects_a_corrupt_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.sqlite");
    let legacy = legacy_database(&path);
    legacy
        .execute_batch("ALTER TABLE sessions ADD COLUMN agent_id TEXT;")
        .unwrap();
    drop(legacy);
    assert!(Store::open(&path).is_err());
    let old = Connection::open(&path).unwrap();
    assert_eq!(
        old.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        6
    );
    assert_eq!(
        old.query_row("SELECT count(*) FROM instances", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert!(old.prepare("SELECT * FROM agents").is_err());
    drop(old);
    let backup = super::sqlite_sidecar(&path, ".pre-agent-identity");
    std::fs::write(backup, b"malformed database").unwrap();
    assert!(Store::open(&path).is_err());
}

#[test]
fn agent_migration_requires_a_backup_from_the_same_schema_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.sqlite");
    let legacy = legacy_database(&path);
    let backup = legacy_database(&sqlite_sidecar(&path, ".pre-agent-identity"));
    backup.pragma_update(None, "user_version", 5).unwrap();
    drop(backup);

    assert!(matches!(
        Store::open(&path),
        Err(StoreError::Corrupt(reason)) if reason == "migration backup failed integrity verification"
    ));
    let version = legacy
        .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
        .unwrap();
    assert_eq!(version, 6);
    assert!(legacy.prepare("SELECT agent_id FROM agents").is_err());
}

#[test]
fn agent_migration_recovers_from_an_interrupted_backup_creation() {
    // A previous migration attempt may have died after creating the final
    // `.pre-agent-identity` sidecar but before `VACUUM INTO` finished writing
    // it (crash / ENOSPC), leaving an empty or truncated-header file. The
    // original database is still intact at v6, so the next open must rebuild
    // the backup rather than brick startup with a corrupt-backup error.
    for interrupted in [&b""[..], &b"SQLite format 3\0"[..]] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite");
        let legacy = legacy_database(&path);
        drop(legacy);
        let backup_path = sqlite_sidecar(&path, ".pre-agent-identity");
        std::fs::write(&backup_path, interrupted).unwrap();

        let store = Store::open(&path).expect(
            "an interrupted empty/partial backup must be rebuilt from the intact legacy DB",
        );
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        drop(store);

        // The published backup is a complete v6 snapshot of the original DB.
        let backup =
            Connection::open_with_flags(&backup_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        assert_eq!(
            backup
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            6
        );
        assert_eq!(
            backup
                .query_row("SELECT count(*) FROM instances", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert!(backup.prepare("SELECT agent_id FROM agents").is_err());
        drop(backup);
        // Migration applied to the live DB with both legacy instances.
        let migrated = Connection::open(&path).unwrap();
        assert_eq!(
            migrated
                .query_row("SELECT count(*) FROM agents", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
        drop(migrated);

        // A valid final backup is never clobbered on later startup.
        let valid_bytes = std::fs::read(&backup_path).unwrap();
        assert_eq!(
            Store::open(&path).unwrap().schema_version().unwrap(),
            SCHEMA_VERSION
        );
        assert_eq!(
            std::fs::read(&backup_path).unwrap(),
            valid_bytes,
            "reopening with a valid backup must leave it byte-identical"
        );
    }
}

#[test]
fn schema_migration_is_idempotent_and_versioned() {
    let (dir, store) = store();
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    drop(store);
    let reopened = Store::open(&dir.path().join("hub.sqlite")).expect("reopen");
    assert_eq!(reopened.schema_version().expect("version"), SCHEMA_VERSION);
}

#[test]
fn migration_recovers_fork_lineage_from_a_confirmed_same_instance_result() {
    let (dir, store) = store();
    store.lock().execute_batch(r#"
        ALTER TABLE sessions DROP COLUMN parent_session_id;
        PRAGMA user_version = 10;
        INSERT INTO sessions
          (authority, public_id, registration, incarnation, native_id, title,
           active, stale, scope_proved, verified_target, generation, updated_at, created_at)
        VALUES
          ('authority', 'parent', 'instance', 'native', 'p', 'Parent', 1, 0, 1, 1, 1, 10, 1),
          ('authority', 'child', 'instance', 'native', 'c', 'Child', 1, 0, 1, 1, 1, 10, 2),
          ('authority', 'foreign', 'other-instance', 'native', 'f', 'Foreign', 1, 0, 1, 1, 1, 10, 2),
          ('authority', 'pending', 'instance', 'native', 'u', 'Unknown', 1, 0, 1, 1, 1, 10, 2);
        INSERT INTO journal
          (authority, grant_id, operation_id, digest, kind, public_session, state, result, created_at, updated_at)
        VALUES
          ('authority', 'grant', 'valid', 'digest', 'fork', 'parent', 'confirmed', '{"session_id":"child"}', 2, 2),
          ('authority', 'grant', 'cross-scope', 'digest', 'fork', 'parent', 'confirmed', '{"session_id":"foreign"}', 3, 3),
          ('authority', 'grant', 'unconfirmed', 'digest', 'fork', 'parent', 'admitted', '{"session_id":"pending"}', 3, 3);
    "#).unwrap();
    drop(store);
    let reopened = Store::open(&dir.path().join("hub.sqlite")).unwrap();
    let conn = reopened.lock();
    let mut rows = conn
        .prepare("SELECT public_id, parent_session_id FROM sessions ORDER BY public_id")
        .unwrap();
    let lineage: Vec<(String, Option<String>)> = rows
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        lineage,
        [
            ("child".into(), Some("parent".into())),
            ("foreign".into(), None),
            ("parent".into(), None),
            ("pending".into(), None),
        ]
    );
}

#[test]
fn attachment_objects_persist_expire_and_purge() {
    let (dir, store) = store();
    let now = now_unix_ms();
    let live = AttachmentObjectRow {
        cache_key: "live".into(),
        object_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        device_id: "device-1".into(),
        session_id: "session-1".into(),
        metadata: vec![1, 2, 3],
        key_sealed: vec![4, 5, 6],
        expires_at_unix_ms: now + 60_000,
    };
    let expired = AttachmentObjectRow {
        cache_key: "expired".into(),
        object_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        device_id: "device-1".into(),
        session_id: "session-1".into(),
        metadata: vec![7],
        key_sealed: vec![8],
        expires_at_unix_ms: now - 1,
    };
    store
        .upsert_attachment_object(authority(), &live)
        .expect("insert live");
    store
        .upsert_attachment_object(authority(), &expired)
        .expect("insert expired");

    drop(store);
    let store = Store::open(&dir.path().join("hub.sqlite")).expect("reopen");
    // Startup cleanup removes the row that expired while the Host was down.
    assert!(store
        .attachment_object(authority(), "expired", now)
        .expect("load expired")
        .is_none());
    let loaded = store
        .attachment_object(authority(), "live", now)
        .expect("load live")
        .expect("live row");
    assert_eq!(loaded.metadata, vec![1, 2, 3]);
    assert_eq!(loaded.key_sealed, vec![4, 5, 6]);

    // A row that expires after startup is deleted on lookup, not returned.
    let stale = AttachmentObjectRow {
        expires_at_unix_ms: now - 1,
        ..live
    };
    store
        .upsert_attachment_object(authority(), &stale)
        .expect("insert stale");
    assert!(store
        .attachment_object(authority(), "live", now)
        .expect("load stale")
        .is_none());
    assert!(store
        .attachment_object(authority(), "live", now)
        .expect("load deleted")
        .is_none());

    let purged = AttachmentObjectRow {
        cache_key: "purged".into(),
        object_id: "cccccccccccccccccccccccccccccccc".into(),
        device_id: "device-1".into(),
        session_id: "session-1".into(),
        metadata: vec![9],
        key_sealed: vec![10],
        expires_at_unix_ms: now - 1,
    };
    store
        .upsert_attachment_object(authority(), &purged)
        .expect("insert purged");
    assert_eq!(
        store.purge_expired_attachment_objects(now).expect("purge"),
        1
    );
}

#[test]
fn session_alias_is_unique_in_both_directions() {
    let (_dir, store) = store();
    instance(&store);
    let generation = store
        .set_instance_checked(authority(), "public-instance", true, now_unix_ms())
        .expect("check");
    let summary = session("native-1");
    store
        .replace_instance_inventory(
            authority(),
            "reg-1",
            generation,
            "inc-1",
            std::slice::from_ref(&summary),
        )
        .expect("inventory");
    let first = store
        .session_by_native(authority(), "reg-1", "native-1")
        .expect("query")
        .expect("row");
    store
        .replace_instance_inventory(authority(), "reg-1", generation, "inc-1", &[summary])
        .expect("inventory");
    let second = store
        .session_by_native(authority(), "reg-1", "native-1")
        .expect("query")
        .expect("row");
    assert_eq!(first.public_id, second.public_id);
    assert!(PublicSessionId::from_hex(&first.public_id).is_ok());
}

#[test]
fn redundant_check_does_not_advance_visibility_generation() {
    let (_dir, store) = store();
    instance(&store);
    let first = store
        .set_instance_checked(authority(), "public-instance", true, now_unix_ms())
        .expect("check");
    let second = store
        .set_instance_checked(authority(), "public-instance", true, now_unix_ms())
        .expect("redundant check");
    assert_eq!(first, second);
    let third = store
        .set_instance_checked(authority(), "public-instance", false, now_unix_ms())
        .expect("uncheck");
    assert!(third > second);
    let fourth = store
        .set_instance_checked(authority(), "public-instance", false, now_unix_ms())
        .expect("redundant uncheck");
    assert_eq!(third, fourth);
}

#[test]
fn stale_generation_and_unshare_do_not_replace_membership() {
    let (_dir, store) = store();
    instance(&store);
    let generation = store
        .set_instance_checked(authority(), "public-instance", true, now_unix_ms())
        .expect("check");
    store
        .replace_instance_inventory(authority(), "reg-1", generation, "inc-1", &[session("a")])
        .expect("inventory");
    assert!(!store
        .replace_instance_inventory(
            authority(),
            "reg-1",
            generation + 1,
            "inc-1",
            &[session("b")]
        )
        .expect("stale page"));
    assert!(store
        .session_by_native(authority(), "reg-1", "b")
        .expect("query")
        .is_none());
    store
        .set_instance_checked(authority(), "public-instance", false, now_unix_ms())
        .expect("uncheck");
    assert!(!store
        .replace_instance_inventory(
            authority(),
            "reg-1",
            generation + 1,
            "inc-1",
            &[session("c")]
        )
        .expect("unchecked page"));
}

#[test]
fn journal_admission_is_durable_and_recovery_marks_unknown() {
    let (_dir, store) = store();
    let entry = NewJournal {
        grant_id: "grant-1",
        operation_id: "op-1",
        digest: "digest",
        kind: "send",
        instance_public: Some("public-instance"),
        public_session: Some("session"),
        incarnation: Some("inc-1"),
    };
    assert!(matches!(
        store.admit_journal(authority(), &entry).expect("admit"),
        Admission::Inserted
    ));
    let existing = store
        .journal_entry(authority(), "grant-1", "op-1")
        .expect("entry")
        .expect("row");
    assert_eq!(existing.state, JournalState::Admitted);
    let recovered = store
        .recover_journal(authority(), "device-1", "op-1")
        .expect("recover");
    // No grant exists for device-1, so recovery must not disclose the row.
    assert!(recovered.is_none());
}

#[test]
fn journal_requires_an_authoritative_grant_match() {
    let (_dir, store) = store();
    let grant = GrantRow {
        grant_id: "grant-1".to_string(),
        device_id: "device-1".to_string(),
        mode: ServiceMode::Cloud,
        public_key: "aa".into(),
        rights: Rights::FULL,
        revoked_at: None,
        created_at: 1,
    };
    store.insert_grant(authority(), &grant).expect("grant");
    let entry = NewJournal {
        grant_id: "grant-1",
        operation_id: "op-1",
        digest: "digest",
        kind: "send",
        instance_public: None,
        public_session: None,
        incarnation: None,
    };
    store.admit_journal(authority(), &entry).expect("admit");
    let live = store
        .recover_journal(authority(), "device-1", "op-1")
        .expect("recover live")
        .expect("row");
    assert_eq!(live.state, JournalState::Admitted);
    assert_eq!(
        store
            .recover_interrupted_admissions()
            .expect("startup recovery"),
        1
    );
    let recovered = store
        .recover_journal(authority(), "device-1", "op-1")
        .expect("recover after restart")
        .expect("row");
    assert_eq!(recovered.state, JournalState::Unknown);
    assert!(store
        .recover_journal(authority(), "device-2", "op-1")
        .expect("recover")
        .is_none());
}

#[test]
fn approval_alias_is_minted_once_per_native_id_and_incarnation() {
    let (_dir, store) = store();
    instance(&store);
    let request = ApprovalRequest {
        native_id: "native-approval".to_string(),
        session: NativeSessionId("native-session".to_string()),
        turn: None,
        tool_name: "bash".to_string(),
        call_id: "call".to_string(),
        reason: "test".to_string(),
        version: 1,
        expires_at_unix_ms: 100,
        native_guard: "guard".to_string(),
    };
    let first = store
        .alias_approval(authority(), "reg-1", "inc-1", "public-session", &request)
        .expect("alias");
    let second = store
        .alias_approval(authority(), "reg-1", "inc-1", "public-session", &request)
        .expect("alias");
    assert_eq!(first.public_id, second.public_id);
    let other = store
        .alias_approval(authority(), "reg-1", "inc-2", "public-session", &request)
        .expect("alias");
    assert_ne!(first.public_id, other.public_id);
}

#[test]
fn approval_alias_replaces_when_native_turn_changes() {
    let (_dir, store) = store();
    instance(&store);
    let request = ApprovalRequest {
        native_id: "native-approval".to_string(),
        session: NativeSessionId("native-session".to_string()),
        turn: Some(NativeTurnId("turn-1".to_string())),
        tool_name: "bash".to_string(),
        call_id: "call".to_string(),
        reason: "test".to_string(),
        version: 1,
        expires_at_unix_ms: 100,
        native_guard: "guard".to_string(),
    };
    let first = store
        .alias_approval(authority(), "reg-1", "inc-1", "public-session", &request)
        .expect("alias");
    let same = store
        .alias_approval(authority(), "reg-1", "inc-1", "public-session", &request)
        .expect("same turn alias");
    assert_eq!(first.public_id, same.public_id);

    let mut next_turn = request.clone();
    next_turn.turn = Some(NativeTurnId("turn-2".to_string()));
    let replaced = store
        .alias_approval(authority(), "reg-1", "inc-1", "public-session", &next_turn)
        .expect("next turn alias");
    assert_ne!(
        first.public_id, replaced.public_id,
        "a recycled native approval id in a new turn must mint a new alias"
    );
    let old = store
        .approval_by_public(authority(), &first.public_id)
        .expect("old approval")
        .expect("old row");
    assert!(old.retired && !old.active);
    let current = store
        .approval_by_native(authority(), "reg-1", "inc-1", "native-approval")
        .expect("native approval")
        .expect("current row");
    assert_eq!(current.public_id, replaced.public_id);
    assert_eq!(current.native_turn.as_deref(), Some("turn-2"));
}

#[test]
fn question_alias_replaces_when_native_turn_changes() {
    let (_dir, store) = store();
    instance(&store);
    let request = QuestionRequest {
        native_id: "native-question".to_string(),
        session: NativeSessionId("native-session".to_string()),
        turn: Some(NativeTurnId("turn-1".to_string())),
        prompt: "prompt".to_string(),
        options: vec![QuestionOption {
            id: "a".to_string(),
            label: "A".to_string(),
        }],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: 100,
        native_guard: "guard".to_string(),
    };
    let first = store
        .alias_question(authority(), "reg-1", "inc-1", "public-session", &request)
        .expect("alias");
    let same = store
        .alias_question(authority(), "reg-1", "inc-1", "public-session", &request)
        .expect("same turn alias");
    assert_eq!(first.public_id, same.public_id);

    let mut next_turn = request.clone();
    next_turn.turn = Some(NativeTurnId("turn-2".to_string()));
    let replaced = store
        .alias_question(authority(), "reg-1", "inc-1", "public-session", &next_turn)
        .expect("next turn alias");
    assert_ne!(
        first.public_id, replaced.public_id,
        "a recycled native question id in a new turn must mint a new alias"
    );
    let old = store
        .question_by_public(authority(), &first.public_id)
        .expect("old question")
        .expect("old row");
    assert!(old.retired && !old.active);
    let current = store
        .question_by_native(authority(), "reg-1", "inc-1", "native-question")
        .expect("native question")
        .expect("current row");
    assert_eq!(current.public_id, replaced.public_id);
    assert_eq!(current.native_turn.as_deref(), Some("turn-2"));
}

#[test]
fn debug_output_redacts_internal_facts() {
    let (_dir, store) = store();
    instance(&store);
    let row = store
        .instance_by_public(authority(), "public-instance")
        .expect("instance")
        .expect("row");
    let rendered = format!("{row:?}");
    assert!(!rendered.contains("fingerprint"));
    assert!(!rendered.contains("reg-1"));
    assert!(!format!("{store:?}").contains("hub.sqlite"));
}

#[test]
fn store_consent_is_scoped_by_authority() {
    let (_dir, store) = store();
    assert!(!store
        .store_consent(authority(), "store-1")
        .expect("consent"));
    store
        .set_store_consent(authority(), "store-1", true, now_unix_ms())
        .expect("set");
    assert!(store
        .store_consent(authority(), "store-1")
        .expect("consent"));
    assert!(!store
        .store_consent("standalone:local", "store-1")
        .expect("consent"));
}

// A history read returns the recent stream content plus its opaque pagination
// cursor. That result is operational traffic, not persisted state: the store
// holds only aliases, journal metadata and attachment bindings, never
// conversation contents or cursors. Round-trip an inventory and a routed
// history read carrying a distinctive cursor/content token, then prove the
// token appears in the returned result but in no table, column or row.
#[tokio::test]
async fn read_history_result_is_not_persisted_as_content() {
    use crate::synthetic::session;
    use crate::{
        AuthorityId, DeviceId, HistoryMessage, Hub, HubConfig, IsolationConfig, OperationKind,
        OperationPayload, OperationTarget, PublicKeyRef, Rights, RoutedOperation, ServiceMode,
        StoreKind, SyntheticAdapter, SyntheticInstanceSpec, CURRENT_PROTOCOL_VERSION,
    };
    let dir = tempfile::tempdir().unwrap();
    let hub =
        Hub::open_with_limits(HubConfig::new(dir.path()), IsolationConfig::default()).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let token = "cursor-7f3a9c2d5e1b";
    let adapter = std::sync::Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-1",
        "Web",
        "endpoint-a",
        StoreKind::Isolated,
    )
    .with_session(session("native-1", "Test", true, true, None))
    .with_history(vec![HistoryMessage {
        message_id: format!("message-{token}"),
        delivery_id: None,
        origin_attempt: None,
        authored_at_unix_ms: 0,
        role: "assistant".into(),
        text: format!("stream content {token}"),
        blocks: Vec::new(),
    }])]));
    hub.register_adapter(adapter.clone()).unwrap();
    let phone = DeviceId::parse("phone").unwrap();
    hub.admit_cloud_device(
        &phone,
        PublicKeyRef::from_public_key(b"phone"),
        Rights::FULL,
    )
    .unwrap();
    let candidate = adapter.candidate("reg-1").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    let sessions = hub
        .sessions(&phone, &instance.public_id)
        .expect("inventory round-trip");
    assert_eq!(sessions.sessions.len(), 1);
    let session_id = sessions.sessions[0].session_id.clone();
    let cursor = HistoryCursor(token.to_string());
    let operation = RoutedOperation {
        operation_id: "history-op-1".into(),
        protocol_version: CURRENT_PROTOCOL_VERSION,
        target: OperationTarget::Session(session_id),
        kind: OperationKind::ReadHistory,
        payload: OperationPayload::ReadHistory {
            cut: Some(cursor.clone()),
            cursor: Some(cursor),
            limit: 50,
            max_bytes: 0,
            exact: None,
        },
        deadline_ms: 5_000,
    };
    let receipt = hub.dispatch(&phone, operation).await.unwrap();
    assert_eq!(receipt.state, crate::ReceiptState::Confirmed);
    let result = receipt.result.expect("history result");
    assert!(
        result.to_string().contains(token),
        "fixture did not return the distinctive history token: {result}"
    );

    let store = hub.store();
    let conn = store.lock();
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(tables.iter().any(|table| table == "journal"), "{tables:?}");
    for table in &tables {
        let select = format!("SELECT * FROM \"{table}\"");
        let mut statement = conn.prepare(&select).unwrap();
        let columns: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        for column in &columns {
            let lowered = column.to_ascii_lowercase();
            assert!(
                !lowered.contains("cursor") && !lowered.contains("history"),
                "store schema persisted a history/cursor column {table}.{column}"
            );
        }
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for (index, column) in columns.iter().enumerate() {
                let value: rusqlite::types::Value = row.get(index).unwrap();
                let text = match value {
                    rusqlite::types::Value::Text(text) => text,
                    rusqlite::types::Value::Blob(bytes) => {
                        String::from_utf8_lossy(&bytes).into_owned()
                    }
                    _ => continue,
                };
                assert!(
                    !text.contains(token),
                    "history token {token} persisted in {table}.{}: {text}",
                    column
                );
            }
        }
    }
}

#[test]
fn journal_state_strings_round_trip() {
    for state in [
        JournalState::Admitted,
        JournalState::Confirmed,
        JournalState::Rejected,
        JournalState::Unknown,
        JournalState::Denied,
        JournalState::FailedBeforeDispatch,
    ] {
        assert_eq!(JournalState::parse(state.as_str()), state);
    }
}

#[test]
fn row_debug_outputs_redact_internal_facts() {
    let grant = GrantRow {
        grant_id: "g".into(),
        device_id: "device-secret".into(),
        mode: ServiceMode::Cloud,
        public_key: "key-secret".into(),
        rights: Rights::FULL,
        revoked_at: Some(1),
        created_at: 1,
    };
    assert!(!format!("{grant:?}").contains("device-secret"));
    assert!(!format!("{grant:?}").contains("key-secret"));
    let session = SessionRow {
        agent_id: "agent".into(),
        public_id: "p".into(),
        registration: "registration-secret".into(),
        incarnation: "inc".into(),
        native_id: "native-secret".into(),
        title: "t".into(),
        cwd: None,
        parent_session_id: None,
        active: true,
        stale: false,
        scope_store_id: None,
        scope_proved: true,
        verified_target: true,
        generation: 1,
        updated_at_unix_ms: 1,
        running: false,
        queued_prompts: 0,
        archived: false,
        needs_confirmation: false,
    };
    assert!(!format!("{session:?}").contains("native-secret"));
    let approval = ApprovalRow {
        public_id: "a".into(),
        registration: "reg".into(),
        incarnation: "inc".into(),
        public_session: "session".into(),
        native_session: "native".into(),
        native_turn: None,
        native_id: "native-approval".into(),
        native_guard: "guard-secret".into(),
        tool_name: "bash".into(),
        call_id: "call".into(),
        reason: "reason".into(),
        version: 1,
        expires_at_unix_ms: 2,
        retired: false,
        active: true,
        decision: None,
        outcome: None,
    };
    assert!(!format!("{approval:?}").contains("guard-secret"));
    let question = QuestionRow {
        public_id: "q".into(),
        registration: "reg".into(),
        incarnation: "inc".into(),
        public_session: "session".into(),
        native_session: "native".into(),
        native_turn: None,
        native_id: "native-question".into(),
        native_guard: "guard-secret".into(),
        prompt: "prompt".into(),
        options: Vec::new(),
        allows_free_text: true,
        answers: None,
        version: 1,
        expires_at_unix_ms: 2,
        retired: false,
        active: true,
        answered: false,
        outcome: None,
    };
    assert!(!format!("{question:?}").contains("guard-secret"));
    let journal = JournalRow {
        grant_id: "g".into(),
        operation_id: "op".into(),
        digest: "d".into(),
        kind: "send".into(),
        instance_public: None,
        public_session: None,
        incarnation: None,
        state: JournalState::Confirmed,
        code: None,
        detail: None,
        result: None,
    };
    assert!(format!("{journal:?}").contains("Confirmed"));
    let attachment = AttachmentRow {
        handle: "h".into(),
        grant_id: "g".into(),
        registration: "reg".into(),
        incarnation: "inc".into(),
        public_session: "session".into(),
        native_handle: "native-secret".into(),
        generation: 1,
        open: true,
    };
    assert!(!format!("{attachment:?}").contains("native-secret"));
}

#[test]
fn open_rejects_a_newer_schema() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("hub.sqlite");
    {
        let connection = Connection::open(&path).expect("connection");
        connection
            .pragma_update(None, "user_version", 99)
            .expect("version");
    }
    assert!(matches!(
        Store::open(&path),
        Err(StoreError::SchemaTooNew {
            found: 99,
            supported: SCHEMA_VERSION
        })
    ));
}

#[test]
fn metadata_and_authority_round_trip() {
    let (dir, store) = store();
    assert!(store.meta_get("missing").expect("meta").is_none());
    store.meta_set("k", "v").expect("set");
    assert_eq!(store.meta_get("k").expect("get"), Some("v".to_string()));
    assert!(store.path().ends_with("hub.sqlite"));
    assert!(store.persisted_authority().expect("none").is_none());
    store
        .persist_authority(authority(), ServiceMode::Cloud)
        .expect("persist");
    assert_eq!(
        store.persisted_authority().expect("some"),
        Some((authority().to_string(), "cloud".to_string()))
    );
    drop(store);
    let _ = dir;
}

#[test]
fn grant_queries_cover_active_revoked_and_key_lookup() {
    let (_dir, store) = store();
    let grant = GrantRow {
        grant_id: "grant-1".into(),
        device_id: "device-1".into(),
        mode: ServiceMode::Cloud,
        public_key: "aa".into(),
        rights: Rights::FULL,
        revoked_at: None,
        created_at: 1,
    };
    store.insert_grant(authority(), &grant).expect("insert");
    assert!(store
        .active_grant_for_device(authority(), "device-1")
        .expect("active")
        .is_some());
    assert!(store
        .grant_for_device_key(authority(), "device-1", "aa")
        .expect("key")
        .is_some());
    assert!(store
        .grant_by_id(authority(), "grant-1")
        .expect("id")
        .is_some());
    store
        .update_grant_rights(authority(), "grant-1", Rights::NONE)
        .expect("rights");
    assert!(store
        .revoke_grant(authority(), "grant-1", "owner", 2)
        .expect("revoke"));
    assert!(!store
        .revoke_grant(authority(), "grant-1", "owner", 3)
        .expect("revoke again"));
    assert!(store
        .latest_grant_for_device(authority(), "device-1")
        .expect("latest")
        .expect("row")
        .revoked_at
        .is_some());
}

#[test]
fn revocations_record_the_highest_generation_and_survive_reopen() {
    let (dir, store) = store();
    assert!(!store.is_revoked(authority(), "device-1").expect("clear"));
    store
        .record_revocation(authority(), "device-1", 3, "replay-3", 7, 8)
        .expect("record");
    assert!(store.is_revoked(authority(), "device-1").expect("revoked"));
    assert_eq!(
        store
            .revocation_generation(authority(), "device-1")
            .expect("generation"),
        Some(3)
    );
    // A stale replay cannot roll the durable fence back.
    store
        .record_revocation(authority(), "device-1", 2, "replay-2", 1, 2)
        .expect("stale replay");
    assert_eq!(
        store
            .revocation_generation(authority(), "device-1")
            .expect("generation"),
        Some(3)
    );
    assert!(!store
        .is_revoked("cloud:other:ws", "device-1")
        .expect("other authority"));

    drop(store);
    let store = Store::open(&dir.path().join("hub.sqlite")).expect("reopen");
    assert!(store.is_revoked(authority(), "device-1").expect("revoked"));
}

#[test]
fn installed_generation_only_moves_forward_and_survives_reopen() {
    let (dir, store) = store();
    assert_eq!(
        store
            .installed_generation(authority(), "device-1")
            .expect("absent"),
        None
    );
    store
        .record_installed_generation(authority(), "device-1", 4, 10)
        .expect("record");
    // A delayed handshake still naming the older generation cannot lower
    // the installed value.
    store
        .record_installed_generation(authority(), "device-1", 2, 20)
        .expect("stale handshake");
    assert_eq!(
        store
            .installed_generation(authority(), "device-1")
            .expect("generation"),
        Some(4)
    );
    store
        .record_installed_generation(authority(), "device-1", 5, 30)
        .expect("advance");
    assert_eq!(
        store
            .installed_generation(authority(), "device-1")
            .expect("generation"),
        Some(5)
    );
    assert_eq!(
        store
            .installed_generation("cloud:other:ws", "device-1")
            .expect("other authority"),
        None
    );

    drop(store);
    let store = Store::open(&dir.path().join("hub.sqlite")).expect("reopen");
    assert_eq!(
        store
            .installed_generation(authority(), "device-1")
            .expect("generation"),
        Some(5)
    );
}

#[test]
fn instance_metadata_and_visibility_generation_helpers() {
    let (_dir, store) = store();
    instance(&store);
    assert!(store
        .instance_by_registration(authority(), "reg-1")
        .expect("registration")
        .is_some());
    assert!(store
        .agent_by_key(authority(), "synthetic", "reg-1")
        .expect("Agent key")
        .is_some());
    let generation = store
        .bump_instance_generation(authority(), "public-instance")
        .expect("bump");
    assert_eq!(generation, 1);
    store
        .update_instance_metadata(
            authority(),
            "public-instance",
            "Renamed",
            &BTreeSet::new(),
            Availability::Stale,
            2,
        )
        .expect("metadata");
    assert_eq!(
        store
            .instance_by_public(authority(), "public-instance")
            .expect("query")
            .expect("row")
            .availability,
        Availability::Stale
    );
    store
        .set_instance_availability(authority(), "public-instance", Availability::Offline, 3)
        .expect("availability");
    store.set_all_offline(authority()).expect("all offline");
    assert_eq!(
        store
            .instance_by_public(authority(), "public-instance")
            .expect("query")
            .expect("row")
            .availability,
        Availability::Offline
    );
}

#[test]
fn set_instance_availability_serializes_a_concurrent_writer() {
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let (dir, store) = store();
    instance(&store);
    // A second open models another embedded writer on the same state file.
    let writer = Store::open(&dir.path().join("hub.sqlite")).expect("second store connection");
    let store = Arc::new(store);

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let entered = Arc::new(Mutex::new(entered_tx));
    let release = Arc::new(Mutex::new(release_rx));
    store.set_availability_write_hook(Some(Arc::new(move || {
        entered
            .lock()
            .unwrap()
            .send(())
            .expect("signal paused availability write");
        release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .expect("release paused availability write");
    })));

    let paused = Arc::clone(&store);
    let first = std::thread::spawn(move || {
        paused.set_instance_availability(authority(), "public-instance", Availability::Stale, 10)
    });
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("availability update paused between read and write");

    let (started_tx, started_rx) = mpsc::channel();
    let second = std::thread::spawn(move || {
        started_tx.send(()).expect("signal second writer");
        writer.set_instance_availability(authority(), "public-instance", Availability::Offline, 20)
    });
    started_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("second writer started");
    // The immediate transaction already owns the write lock, so this writer
    // blocks here until the first commit. A deferred read-then-write would let
    // it commit into the first writer's read snapshot instead, and the first
    // write would then fail with `SQLITE_BUSY_SNAPSHOT`.
    std::thread::sleep(Duration::from_millis(100));

    store.set_availability_write_hook(None);
    release_tx.send(()).expect("release availability write");

    let first = first.join().expect("first writer thread");
    let second = second.join().expect("second writer thread");
    assert!(
        first.is_ok(),
        "a commit between the read and write must not fail the update: {first:?}"
    );
    assert!(second.is_ok(), "the second writer must commit: {second:?}");
    assert_eq!(
        store
            .instance_by_public(authority(), "public-instance")
            .expect("query")
            .expect("row")
            .availability,
        Availability::Offline,
        "the later writer's state is committed"
    );
}

#[test]
fn approval_admission_distinguishes_late_and_duplicate_decisions() {
    let (_dir, store) = store();
    instance(&store);
    let expires_at = now_unix_ms() + 60_000;
    let request = ApprovalRequest {
        native_id: "native-approval".into(),
        session: NativeSessionId("native-session".into()),
        turn: None,
        tool_name: "test".into(),
        call_id: "call".into(),
        reason: "test".into(),
        version: 1,
        expires_at_unix_ms: expires_at,
        native_guard: "guard".into(),
    };
    let alias = store
        .alias_approval(authority(), "reg-1", "inc-1", "public-session", &request)
        .unwrap();
    let admit = |operation_id, now| {
        let entry = NewJournal {
            grant_id: "grant-1",
            operation_id,
            digest: "digest",
            kind: "approve",
            instance_public: None,
            public_session: None,
            incarnation: None,
        };
        store
            .admit_approval(authority(), &entry, &alias.public_id, "approve", now)
            .unwrap()
    };

    // Model the deadline crossing between the router's read and the write.
    assert!(matches!(
        admit("late", expires_at),
        ApprovalAdmission::Expired
    ));
    assert!(matches!(
        admit("winner", expires_at - 1),
        ApprovalAdmission::Inserted
    ));
    assert!(matches!(
        admit("loser", expires_at - 1),
        ApprovalAdmission::AlreadyResolved
    ));
    store.retire_approvals(authority(), "reg-1").unwrap();
    assert!(matches!(
        admit("retired", expires_at - 1),
        ApprovalAdmission::Unavailable
    ));
}

#[test]
fn approval_and_question_reservations_are_single_use() {
    let (_dir, store) = store();
    instance(&store);
    let request = ApprovalRequest {
        native_id: "native-approval".into(),
        session: NativeSessionId("native-session".into()),
        turn: None,
        tool_name: "bash".into(),
        call_id: "call".into(),
        reason: "test".into(),
        version: 1,
        expires_at_unix_ms: now_unix_ms() + 60_000,
        native_guard: "guard".into(),
    };
    let alias = store
        .alias_approval(authority(), "reg-1", "inc-1", "public-session", &request)
        .expect("alias");
    let entry = NewJournal {
        grant_id: "grant-1",
        operation_id: "op-approval",
        digest: "digest",
        kind: "approve",
        instance_public: None,
        public_session: None,
        incarnation: None,
    };
    assert!(matches!(
        store
            .admit_approval(
                authority(),
                &entry,
                &alias.public_id,
                "approve",
                now_unix_ms()
            )
            .expect("admit"),
        ApprovalAdmission::Inserted
    ));
    assert!(matches!(
        store
            .admit_approval(
                authority(),
                &entry,
                &alias.public_id,
                "approve",
                now_unix_ms()
            )
            .expect("again"),
        ApprovalAdmission::Existing(_)
    ));
    store
        .complete_approval(authority(), &alias.public_id, "confirmed")
        .expect("complete");
    assert!(store
        .approval_by_native(authority(), "reg-1", "inc-1", "native-approval")
        .expect("native")
        .is_some());
    store
        .retire_approvals(authority(), "reg-1")
        .expect("retire");
    assert!(store
        .approval_by_native(authority(), "reg-1", "inc-1", "native-approval")
        .expect("native")
        .is_none());

    let question = QuestionRequest {
        native_id: "native-question".into(),
        session: NativeSessionId("native-session".into()),
        turn: None,
        prompt: "prompt".into(),
        options: vec![QuestionOption {
            id: "a".into(),
            label: "A".into(),
        }],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: now_unix_ms() + 60_000,
        native_guard: "guard".into(),
    };
    let question_alias = store
        .alias_question(authority(), "reg-1", "inc-1", "public-session", &question)
        .expect("question alias");
    let question_entry = NewJournal {
        grant_id: "grant-1",
        operation_id: "op-question",
        digest: "digest",
        kind: "answer_question",
        instance_public: None,
        public_session: None,
        incarnation: None,
    };
    assert!(matches!(
        store
            .admit_answer(
                authority(),
                &question_entry,
                &question_alias.public_id,
                now_unix_ms()
            )
            .expect("admit"),
        Admission::Inserted
    ));
    store
        .complete_question(authority(), &question_alias.public_id, "confirmed")
        .expect("complete");
    assert!(store
        .question_by_native(authority(), "reg-1", "inc-1", "native-question")
        .expect("native")
        .is_some());
    store
        .retire_questions(authority(), "reg-1")
        .expect("retire");
    assert!(store
        .question_by_native(authority(), "reg-1", "inc-1", "native-question")
        .expect("native")
        .is_none());
}

#[test]
fn native_resolution_closes_approval_and_question_admission() {
    let (_dir, store) = store();
    instance(&store);
    let now = now_unix_ms();
    let approval_request = ApprovalRequest {
        native_id: "native-approval".into(),
        session: NativeSessionId("native-session".into()),
        turn: None,
        tool_name: "bash".into(),
        call_id: "call".into(),
        reason: "test".into(),
        version: 1,
        expires_at_unix_ms: now + 60_000,
        native_guard: "guard".into(),
    };
    let approval = store
        .alias_approval(
            authority(),
            "reg-1",
            "inc-1",
            "public-session",
            &approval_request,
        )
        .expect("approval alias");
    store
        .complete_approval(authority(), &approval.public_id, "resolved")
        .expect("native approval resolution");
    let approval_entry = NewJournal {
        grant_id: "grant-1",
        operation_id: "op-stale-approval",
        digest: "digest",
        kind: "approve",
        instance_public: None,
        public_session: None,
        incarnation: None,
    };
    assert!(
        matches!(
            store
                .admit_approval(
                    authority(),
                    &approval_entry,
                    &approval.public_id,
                    "approve",
                    now
                )
                .expect("admit approval"),
            ApprovalAdmission::AlreadyResolved
        ),
        "a natively resolved approval must not reserve a new decision"
    );
    assert_eq!(
        store
            .approval_by_public(authority(), &approval.public_id)
            .expect("row")
            .expect("row")
            .decision,
        None,
        "a refused stale decision must not write a decision"
    );

    let question_request = QuestionRequest {
        native_id: "native-question".into(),
        session: NativeSessionId("native-session".into()),
        turn: None,
        prompt: "prompt".into(),
        options: vec![QuestionOption {
            id: "a".into(),
            label: "A".into(),
        }],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: now + 60_000,
        native_guard: "guard".into(),
    };
    let question = store
        .alias_question(
            authority(),
            "reg-1",
            "inc-1",
            "public-session",
            &question_request,
        )
        .expect("question alias");
    store
        .complete_question(authority(), &question.public_id, "resolved")
        .expect("native question resolution");
    let question_entry = NewJournal {
        grant_id: "grant-1",
        operation_id: "op-stale-answer",
        digest: "digest",
        kind: "answer_question",
        instance_public: None,
        public_session: None,
        incarnation: None,
    };
    assert!(
        matches!(
            store
                .admit_answer(authority(), &question_entry, &question.public_id, now)
                .expect("admit question"),
            Admission::DecisionTaken
        ),
        "a natively resolved question must not reserve a new answer"
    );
    let row = store
        .question_by_public(authority(), &question.public_id)
        .expect("row")
        .expect("row");
    assert!(
        !row.answered,
        "a refused stale answer must not set answered"
    );
    assert_eq!(
        row.outcome.as_deref(),
        Some("resolved"),
        "a refused stale answer must preserve the native resolution"
    );
}

#[test]
fn restart_recovery_releases_admitted_approval_and_question_reservations() {
    let (_dir, store) = store();
    instance(&store);
    let now = now_unix_ms();
    let approval_request = ApprovalRequest {
        native_id: "native-approval".into(),
        session: NativeSessionId("native-session".into()),
        turn: None,
        tool_name: "bash".into(),
        call_id: "call".into(),
        reason: "test".into(),
        version: 1,
        expires_at_unix_ms: now + 60_000,
        native_guard: "guard".into(),
    };
    let approval = store
        .alias_approval(
            authority(),
            "reg-1",
            "inc-1",
            "public-session",
            &approval_request,
        )
        .expect("approval alias");
    let approval_entry = NewJournal {
        grant_id: "grant-1",
        operation_id: "op-approval-admitted",
        digest: "digest",
        kind: "approve",
        instance_public: None,
        public_session: None,
        incarnation: None,
    };
    assert!(matches!(
        store
            .admit_approval(
                authority(),
                &approval_entry,
                &approval.public_id,
                "approve",
                now
            )
            .expect("admit approval"),
        ApprovalAdmission::Inserted
    ));
    let question_request = QuestionRequest {
        native_id: "native-question".into(),
        session: NativeSessionId("native-session".into()),
        turn: None,
        prompt: "prompt".into(),
        options: vec![QuestionOption {
            id: "a".into(),
            label: "A".into(),
        }],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: now + 60_000,
        native_guard: "guard".into(),
    };
    let question = store
        .alias_question(
            authority(),
            "reg-1",
            "inc-1",
            "public-session",
            &question_request,
        )
        .expect("question alias");
    let question_entry = NewJournal {
        grant_id: "grant-1",
        operation_id: "op-question-admitted",
        digest: "digest",
        kind: "answer_question",
        instance_public: None,
        public_session: None,
        incarnation: None,
    };
    assert!(matches!(
        store
            .admit_answer(authority(), &question_entry, &question.public_id, now)
            .expect("admit question"),
        Admission::Inserted
    ));
    // Both reservations mark the alias decided, so nothing asks for
    // confirmation while the previous Host's outcomes are unresolved.
    assert!(store
        .sessions_needing_confirmation(authority())
        .expect("confirmation")
        .is_empty());

    let recovered = store
        .recover_interrupted_admissions()
        .expect("recover admissions");
    assert_eq!(recovered, 2, "both admitted journal rows are reconciled");
    for operation_id in ["op-approval-admitted", "op-question-admitted"] {
        let row = store
            .journal_entry(authority(), "grant-1", operation_id)
            .expect("journal entry")
            .expect("row");
        assert_eq!(row.state, JournalState::Unknown);
        assert_eq!(
            row.detail.as_deref(),
            Some(super::journal::RECOVERED_AFTER_RESTART_DETAIL)
        );
    }
    let approval = store
        .approval_by_public(authority(), &approval.public_id)
        .expect("approval")
        .expect("row");
    assert_eq!(
        approval.decision, None,
        "an interrupted decision is retryable"
    );
    assert_eq!(approval.outcome, None);
    let question = store
        .question_by_public(authority(), &question.public_id)
        .expect("question")
        .expect("row");
    assert!(!question.answered, "an interrupted answer is retryable");
    assert_eq!(question.outcome, None);
    assert!(
        store
            .sessions_needing_confirmation(authority())
            .expect("confirmation")
            .contains("public-session"),
        "the released reservations ask for confirmation again"
    );
}

#[test]
fn attachment_round_trip_and_close() {
    let (_dir, store) = store();
    store
        .insert_attachment(
            authority(),
            "handle-1",
            "grant-1",
            "reg-1",
            "inc-1",
            "session-1",
            "native-handle",
            1,
        )
        .expect("insert");
    let attachment = store
        .attachment(authority(), "handle-1")
        .expect("get")
        .expect("row");
    assert!(attachment.open);
    assert_eq!(attachment.native_handle, "native-handle");
    store
        .close_attachment(authority(), "handle-1")
        .expect("close");
    assert!(
        !store
            .attachment(authority(), "handle-1")
            .expect("get")
            .expect("row")
            .open
    );
}

#[test]
fn sessions_needing_confirmation_tracks_active_unresolved_approvals_and_questions() {
    let (_dir, store) = store();
    instance(&store);
    let approval_req = ApprovalRequest {
        native_id: "native-appr".into(),
        session: NativeSessionId("native-a".into()),
        turn: None,
        tool_name: "bash".into(),
        call_id: "call-1".into(),
        reason: "confirm".into(),
        version: 1,
        expires_at_unix_ms: now_unix_ms() + 60_000,
        native_guard: "guard".into(),
    };
    let approval = store
        .alias_approval(authority(), "reg-1", "inc-1", "session-a", &approval_req)
        .expect("approval");
    let question_req = QuestionRequest {
        native_id: "native-q".into(),
        session: NativeSessionId("native-b".into()),
        turn: None,
        prompt: "choose".into(),
        options: vec![QuestionOption {
            id: "a".into(),
            label: "A".into(),
        }],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: now_unix_ms() + 60_000,
        native_guard: "guard".into(),
    };
    let question = store
        .alias_question(authority(), "reg-1", "inc-1", "session-b", &question_req)
        .expect("question");
    let pending = store
        .sessions_needing_confirmation(authority())
        .expect("pending");
    assert!(pending.contains("session-a"));
    assert!(pending.contains("session-b"));

    // Completing the approval clears session-a while session-b remains pending.
    store
        .complete_approval(authority(), &approval.public_id, "approved")
        .expect("complete approval");
    let pending = store
        .sessions_needing_confirmation(authority())
        .expect("pending after approval");
    assert!(!pending.contains("session-a"));
    assert!(pending.contains("session-b"));

    // Completing the question clears session-b as well.
    store
        .complete_question(authority(), &question.public_id, "answered")
        .expect("complete question");
    let pending = store
        .sessions_needing_confirmation(authority())
        .expect("pending after question");
    assert!(pending.is_empty());

    // Expired approvals and questions must not mark sessions as needing confirmation.
    let expired_approval = ApprovalRequest {
        native_id: "native-appr-expired".into(),
        session: NativeSessionId("native-c".into()),
        turn: None,
        tool_name: "bash".into(),
        call_id: "call-exp".into(),
        reason: "expired".into(),
        version: 1,
        expires_at_unix_ms: now_unix_ms() - 1_000,
        native_guard: "guard".into(),
    };
    store
        .alias_approval(
            authority(),
            "reg-1",
            "inc-1",
            "session-expired-a",
            &expired_approval,
        )
        .expect("expired approval");
    let expired_question = QuestionRequest {
        native_id: "native-q-expired".into(),
        session: NativeSessionId("native-d".into()),
        turn: None,
        prompt: "expired".into(),
        options: vec![QuestionOption {
            id: "a".into(),
            label: "A".into(),
        }],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: now_unix_ms() - 1_000,
        native_guard: "guard".into(),
    };
    store
        .alias_question(
            authority(),
            "reg-1",
            "inc-1",
            "session-expired-q",
            &expired_question,
        )
        .expect("expired question");
    let pending = store
        .sessions_needing_confirmation(authority())
        .expect("pending with expired");
    assert!(
        pending.is_empty(),
        "expired approvals/questions must not report needs_confirmation: {pending:?}"
    );
}

#[test]
fn record_session_activity_advances_updated_at_and_sync_never_regresses_it() {
    let (_dir, store) = store();
    let public_instance = instance(&store);
    let generation = store
        .set_instance_checked(authority(), &public_instance, true, now_unix_ms())
        .expect("check");
    let mut initial = session("native-unread");
    initial.updated_at_unix_ms = 1_000;
    initial.running = true;
    store
        .replace_instance_inventory(authority(), "reg-1", generation, "inc-1", &[initial])
        .expect("initial sync");
    let rows = store
        .sessions_for_instance(authority(), "reg-1")
        .expect("list");
    let public_id = rows[0].public_id.clone();

    // Completing a turn updates running=false and advances updated_at monotonically.
    assert!(store
        .record_session_activity(authority(), &public_id, false, Some(2_000))
        .expect("record activity"));
    let after_end = store
        .sessions_for_instance(authority(), "reg-1")
        .expect("list after end");
    assert!(!after_end[0].running);
    assert_eq!(after_end[0].updated_at_unix_ms, 2_000);

    // A later adapter inventory crawl carrying an older updated_at must not
    // regress the monotonic watermark back to the prompt timestamp.
    let mut stale_crawl = session("native-unread");
    stale_crawl.updated_at_unix_ms = 1_000;
    stale_crawl.running = false;
    store
        .replace_instance_inventory(authority(), "reg-1", generation, "inc-1", &[stale_crawl])
        .expect("stale sync");
    let after_sync = store
        .sessions_for_instance(authority(), "reg-1")
        .expect("list after sync");
    assert_eq!(after_sync[0].updated_at_unix_ms, 2_000);

    // Background attention changes toggle needs_confirmation immediately and
    // return false on a no-op write.
    assert!(store
        .set_session_needs_confirmation(authority(), &public_id, true)
        .expect("set needs_confirmation true"));
    assert!(!store
        .set_session_needs_confirmation(authority(), &public_id, true)
        .expect("noop needs_confirmation true"));
    assert!(
        store
            .sessions_for_instance(authority(), "reg-1")
            .expect("list after attention")[0]
            .needs_confirmation
    );
    assert!(store
        .set_session_needs_confirmation(authority(), &public_id, false)
        .expect("clear needs_confirmation"));
    assert!(
        !store
            .sessions_for_instance(authority(), "reg-1")
            .expect("list after clear")[0]
            .needs_confirmation
    );
}
