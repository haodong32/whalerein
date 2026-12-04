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
