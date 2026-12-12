use super::*;

fn prompt(display_name: &str, os_family: &str) -> PairingPrompt {
    PairingPrompt {
        host_id: "host-1".into(),
        access_url: "https://access.example.test".into(),
        fingerprint: "ab".repeat(32),
        fingerprint_display: "AB:CD".into(),
        display_name: display_name.into(),
        os_family: os_family.into(),
    }
}

#[test]
fn preview_line_is_shown_only_when_a_field_is_present() {
    let both = pairing_prompt_lines(&prompt("Studio Mac", "macos"));
    assert_eq!(both[0], "Host: Studio Mac (macos)");
    assert_eq!(both.len(), 4);
    assert!(both.iter().any(|line| line == "Host ID: host-1"));
    assert!(both
        .iter()
        .any(|line| line == "Access: https://access.example.test"));
    assert!(both.iter().any(|line| line == "Fingerprint: AB:CD"));

    let display_only = pairing_prompt_lines(&prompt("Studio Mac", ""));
    assert_eq!(display_only[0], "Host: Studio Mac");

    let os_only = pairing_prompt_lines(&prompt("", "macos"));
    assert_eq!(os_only[0], "Host: macos");

    let absent = pairing_prompt_lines(&prompt("", ""));
    assert_eq!(absent.len(), 3);
    assert!(absent.iter().all(|line| !line.starts_with("Host: ")));
    assert_eq!(absent[0], "Host ID: host-1");
}

#[test]
fn preview_line_strips_controls_and_is_bounded() {
    let hostile = prompt(&format!("Stu\ndio\u{1b}[31m{}", "x".repeat(500)), "mac\tos");
    let lines = pairing_prompt_lines(&hostile);
    let line = &lines[0];
    assert!(line.starts_with("Host: Studio[31m"), "{line}");
    assert!(!line.chars().any(char::is_control), "{line:?}");
    assert!(!line.contains('\u{1b}'), "{line:?}");
    assert!(
        line.len() <= "Host: ".len() + (MAX_PAIRING_PREVIEW_CHARS * 2) + 2,
        "unbounded preview: {} bytes",
        line.len()
    );
}

#[test]
fn image_paths_become_bounded_proto_images() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pixel.png");
    std::fs::write(&path, b"png").unwrap();
    let images = whalerein_core::api::load_message_images(&[path.display().to_string()]).unwrap();
    assert_eq!(images[0].media_type, "image/png");
    assert_eq!(images[0].name, "pixel.png");
    assert_eq!(images[0].data, b"png");

    let text = dir.path().join("note.txt");
    std::fs::write(&text, b"no").unwrap();
    assert!(whalerein_core::api::load_message_images(&[text.display().to_string()]).is_err());
}

#[test]
fn pairing_prompt_lines_sanitizes_host_id_access_url_and_fingerprint() {
    let hostile = PairingPrompt {
        host_id: "host-\u{1b}[31m1\u{1b}[0m".into(),
        access_url: "https://access.example.test/\u{1b}]8;;http://evil\u{7}click".into(),
        fingerprint: "ab".repeat(32),
        fingerprint_display: "AB:\u{1b}[2JCD".into(),
        display_name: "Studio".into(),
        os_family: "macos".into(),
    };
    let lines = pairing_prompt_lines(&hostile);
    for line in &lines {
        assert!(
            !line.contains('\u{1b}') && !line.chars().any(char::is_control),
            "unsanitized control/escape sequence leaked in pairing prompt line: {line:?}"
        );
    }
}

#[test]
fn cloud_connect_pending_pairing_recovers_when_host_omitted_or_display_name() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("client.toml");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        &config_path,
        format!(
            "version = 1\nservice = \"whalerein_cloud\"\ndata_dir = {:?}\n",
            data_dir.to_str().unwrap()
        ),
    )
    .unwrap();
    let secrets = std::sync::Arc::new(whalerein_core::MemorySecretStore::new());
    let core = Core::open(&config_path, secrets).unwrap();
    std::fs::create_dir_all(core.data_dir()).unwrap();
    let host_a = "0123456789abcdef0123456789abcdef";
    let host_b = "fedcba9876543210fedcba9876543210";
    let op_a = "op-cloud-a";
    let op_b = "op-cloud-b";
    std::fs::write(
        core.data_dir().join("cloud-pending-pairings.json"),
        serde_json::json!({ host_a: op_a, host_b: op_b }).to_string(),
    )
    .unwrap();

    // 1. Omitted host (`whalerein host connect`) with resolved host_id recovers the exact pairing
    //    even when multiple Cloud pairings are pending.
    let omitted = Command::Connect {
        host: None,
        invite_stdin: false,
        fingerprint: None,
        name: None,
    };
    assert_eq!(
        pending_pairing(&core, &omitted, Some(host_b)).unwrap(),
        Some((op_b.into(), host_b.into())),
        "omitted host in Cloud connect must recover the exact resolved host_id"
    );

    // 2. Display-name selector (`whalerein host connect "Studio Mac"`) with resolved host_id
    //    recovers the exact pairing without guessing.
    let by_name = Command::Connect {
        host: Some("Studio Mac".into()),
        invite_stdin: false,
        fingerprint: None,
        name: None,
    };
    assert_eq!(
        pending_pairing(&core, &by_name, Some(host_b)).unwrap(),
        Some((op_b.into(), host_b.into())),
        "display-name selector in Cloud connect must recover the exact resolved host_id"
    );

    // 3. Without a resolved host_id, an unresolved display name does not guess across pairings.
    assert_eq!(pending_pairing(&core, &by_name, None).unwrap(), None);
}
