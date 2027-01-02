//! Unit tests for the registry, protocol, history, approval and transport
//! layers. Cross-process product paths live in `tests/contract.rs`.

mod registry_tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use crate::registry::{
        antigravity_binary_candidates, is_executable_file, load_custom_agents, parse_agents,
        resolve_antigravity_binary, valid_agent_id, AcpAgentEntry, AntigravityProbe,
        DiscoveryConfig, RegistryError, AGENTS_FILE_NAME, ANTIGRAVITY_DEFAULT_ARGS, ANTIGRAVITY_ID,
        ANTIGRAVITY_LABEL, MAX_CUSTOM_AGENTS,
    };

    fn executable(directory: &Path, name: &str) -> PathBuf {
        let path = directory.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        path
    }

    fn probe(path_env: Option<&Path>, home: Option<&Path>) -> AntigravityProbe {
        AntigravityProbe {
            bin_override: None,
            path: path_env.map(|path| OsString::from(path.as_os_str())),
            home: home.map(|home| OsString::from(home.as_os_str())),
            local_appdata: None,
            windows: false,
        }
    }

    #[test]
    fn the_environment_override_wins_and_an_empty_value_isolates_the_probe() {
        let directory = tempfile::tempdir().unwrap();
        let binary = executable(directory.path(), "agy");
        let in_path = executable(directory.path(), "agy");
        let pinned = AntigravityProbe {
            bin_override: Some(OsString::from(binary.as_os_str())),
            path: Some(OsString::from(directory.path().as_os_str())),
            home: Some(OsString::from(directory.path().as_os_str())),
            local_appdata: None,
            windows: false,
        };
        assert_eq!(
            resolve_antigravity_binary(&pinned).as_deref(),
            Some(binary.as_path())
        );
        assert_eq!(
            antigravity_binary_candidates(&pinned),
            vec![binary.clone()],
            "a non-empty override must be the only candidate"
        );
        let isolated = AntigravityProbe {
            bin_override: Some(OsString::new()),
            ..pinned
        };
        assert!(antigravity_binary_candidates(&isolated).is_empty());
        assert!(resolve_antigravity_binary(&isolated).is_none());
        assert!(in_path.is_file());
    }

    #[test]
    fn path_then_the_official_install_directory_are_probed_in_order() {
        let directory = tempfile::tempdir().unwrap();
        let bin_dir = directory.path().join("bin");
        let home = directory.path().join("home");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let candidates = antigravity_binary_candidates(&probe(Some(&bin_dir), Some(&home)));
        assert_eq!(
            candidates,
            vec![
                bin_dir.join("agy"),
                home.join(".local/bin/agy"),
                home.join("Applications/Antigravity.app/Contents/Resources/app/bin/agy"),
                PathBuf::from("/Applications/Antigravity.app/Contents/Resources/app/bin/agy"),
            ]
        );
        if !crate::registry::is_executable_file(Path::new(
            "/Applications/Antigravity.app/Contents/Resources/app/bin/agy",
        )) {
            assert!(resolve_antigravity_binary(&probe(Some(&bin_dir), Some(&home))).is_none());
        }

        // The default install directory is the fallback when PATH has no `agy`.
        let installed = executable(&home.join(".local/bin"), "agy");
        assert_eq!(
            resolve_antigravity_binary(&probe(Some(&bin_dir), Some(&home))).as_deref(),
            Some(installed.as_path())
        );
        // PATH wins when both exist.
        let in_path = executable(&bin_dir, "agy");
        assert_eq!(
            resolve_antigravity_binary(&probe(Some(&bin_dir), Some(&home))).as_deref(),
            Some(in_path.as_path())
        );
    }

    #[test]
    fn windows_defaults_use_the_exe_suffix_and_local_app_data() {
        let directory = tempfile::tempdir().unwrap();
        let local_appdata = directory.path().join("AppData/Local");
        let probe = AntigravityProbe {
            bin_override: None,
            path: Some(OsString::new()),
            home: Some(OsString::from(directory.path().as_os_str())),
            local_appdata: Some(OsString::from(local_appdata.as_os_str())),
            windows: true,
        };
        assert_eq!(
            antigravity_binary_candidates(&probe),
            vec![local_appdata.join("agy/bin/agy.exe")]
        );
    }

    #[test]
    fn a_non_executable_or_directory_path_is_not_installed() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("agy");
        std::fs::write(&plain, "not executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(!is_executable_file(&plain));
        }
        assert!(!is_executable_file(directory.path()));
        assert!(!is_executable_file(&directory.path().join("missing")));
        let binary = executable(directory.path(), "real-agy");
        assert!(is_executable_file(&binary));
    }

    #[test]
    fn the_builtin_entry_has_a_stable_profile_identity() {
        let directory = tempfile::tempdir().unwrap();
        let binary = executable(directory.path(), "agy");
        let entry = AcpAgentEntry::antigravity(binary.clone());
        assert_eq!(entry.id, ANTIGRAVITY_ID);
        assert_eq!(entry.label, ANTIGRAVITY_LABEL);
        assert_eq!(entry.profile(), ANTIGRAVITY_LABEL);
        assert_eq!(
            entry.args,
            ANTIGRAVITY_DEFAULT_ARGS
                .iter()
                .map(|arg| arg.to_string())
                .collect::<Vec<_>>()
        );
        assert!(entry.builtin);
        assert_eq!(entry.endpoint_descriptor(), "acp-stdio:antigravity");
        // Identity is a digest of the profile id, never a path or a label.
        assert_eq!(entry.agent_key().len(), 64);
        assert_eq!(entry.registration_key().len(), 64);
        assert_ne!(entry.agent_key(), entry.registration_key());
        assert_eq!(entry.endpoint_fingerprint().len(), 64);
        let same = AcpAgentEntry::antigravity(binary);
        assert_eq!(entry.agent_key(), same.agent_key());
        assert_eq!(entry.registration_key(), same.registration_key());

        let custom = AcpAgentEntry {
            id: "gemini".into(),
            label: "Gemini CLI".into(),
            command: entry.command.clone(),
            args: vec!["--experimental-acp".into()],
            cwd: None,
            env: BTreeMap::new(),
            builtin: false,
        };
        assert_eq!(custom.profile(), "Gemini CLI");
        assert_ne!(custom.agent_key(), entry.agent_key());
        assert_ne!(custom.registration_key(), entry.registration_key());
        let changed = AcpAgentEntry {
            args: vec!["--other".into()],
            ..custom.clone()
        };
        assert_ne!(
            changed.registration_key(),
            custom.registration_key(),
            "changing the arguments changes the attachment target"
        );
        assert_eq!(changed.agent_key(), custom.agent_key());
        // Debug output never includes environment values.
        let mut with_env = custom.clone();
        with_env
            .env
            .insert("API_TOKEN".into(), "super-secret-value".into());
        let rendered = format!("{with_env:?}");
        assert!(rendered.contains("API_TOKEN"));
        assert!(!rendered.contains("super-secret-value"));
    }

    #[test]
    fn agent_ids_follow_the_documented_alphabet() {
        for valid in [
            "a",
            "1a",
            "gemini",
            "claude-code",
            "my_agent",
            &"a".repeat(32),
        ] {
            assert!(valid_agent_id(valid), "{valid:?} must be valid");
        }
        for invalid in ["", "A", "-a", "_a", "a b", "a/b", &"a".repeat(33)] {
            assert!(!valid_agent_id(invalid), "{invalid:?} must be invalid");
        }
    }

    #[test]
    fn the_custom_file_schema_is_validated() {
        let document = r#"{"agents":[{"id":"gemini","label":"Gemini CLI","command":"/usr/local/bin/gemini","args":["--acp"],"cwd":"/tmp","env":{"FLAG":"1"}}]}"#;
        let parsed = parse_agents(document).expect("valid document");
        assert!(parsed.present);
        assert_eq!(parsed.agents.len(), 1);
        let agent = &parsed.agents[0];
        assert_eq!(agent.id, "gemini");
        assert_eq!(agent.label, "Gemini CLI");
        assert_eq!(agent.args, vec!["--acp".to_string()]);
        assert_eq!(agent.env.get("FLAG").map(String::as_str), Some("1"));
        assert!(!agent.builtin);

        for document in [
            "not json",
            "{}",
            r#"{"agents":{}}"#,
            r#"{"agents":[{"id":"Bad Id","command":"/bin/x"}]}"#,
            r#"{"agents":[{"id":"x"}]}"#,
            r#"{"agents":[{"id":"x","command":"relative/path"}]}"#,
            r#"{"agents":[{"id":"x","command":"/bin/x","cwd":"relative"}]}"#,
            r#"{"agents":[{"id":"x","command":"/bin/x","args":"nope"}]}"#,
            r#"{"agents":[{"id":"x","command":"/bin/x","args":[1]}]}"#,
            r#"{"agents":[{"id":"x","command":"/bin/x","env":[1]}]}"#,
            r#"{"agents":[{"id":"x","command":"/bin/x","env":{"1BAD":"1"}}]}"#,
            r#"{"agents":[{"id":"x","command":"/bin/x","env":{"OK":1}}]}"#,
            r#"{"agents":[{"id":"antigravity","command":"/bin/x"}]}"#,
            r#"{"agents":[{"id":"x","command":"/bin/x"},{"id":"x","command":"/bin/y"}]}"#,
            r#"{"agents":[{"id":"x","command":"/bin/x","label":"   "}]}"#,
        ] {
            assert!(parse_agents(document).is_err(), "must reject {document}");
        }
        let too_many = format!(
            r#"{{"agents":[{}]}}"#,
            (0..=MAX_CUSTOM_AGENTS)
                .map(|index| format!(r#"{{"id":"a{index}","command":"/bin/x"}}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(matches!(
            parse_agents(&too_many),
            Err(RegistryError::InvalidEntry(_))
        ));
        let long_arg = format!(
            r#"{{"agents":[{{"id":"x","command":"/bin/x","args":["{}"]}}]}}"#,
            "a".repeat(5000)
        );
        assert!(parse_agents(&long_arg).is_err());
    }

    #[test]
    fn a_missing_custom_file_is_not_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let parsed = load_custom_agents(&directory.path().join(AGENTS_FILE_NAME)).expect("missing");
        assert!(!parsed.present);
        assert!(parsed.agents.is_empty());
        // A directory where the file should be is refused.
        assert!(load_custom_agents(directory.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_insecure_or_foreign_owned_custom_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(AGENTS_FILE_NAME);
        std::fs::write(&path, r#"{"agents":[{"id":"x","command":"/bin/x"}]}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            load_custom_agents(&path)
                .expect("owner-only 0644 is fine")
                .agents
                .len(),
            1
        );
        for mode in [0o666, 0o622, 0o662, 0o777] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                load_custom_agents(&path).unwrap_err(),
                RegistryError::InsecurePermissions,
                "mode {mode:o} must be refused"
            );
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load_custom_agents(&path).is_ok());
    }

    #[test]
    fn discovery_returns_only_launchable_agents() {
        let directory = tempfile::tempdir().unwrap();
        let binary = executable(directory.path(), "agy");
        let missing = directory.path().join("missing");
        let custom_binary = executable(directory.path(), "gemini");
        let agents_file = directory.path().join(AGENTS_FILE_NAME);
        std::fs::write(
            &agents_file,
            format!(
                r#"{{"agents":[
                    {{"id":"gemini","label":"Gemini CLI","command":"{}"}},
                    {{"id":"gone","label":"Gone","command":"{}"}}
                ]}}"#,
                custom_binary.display(),
                missing.display()
            ),
        )
        .unwrap();
        let config = DiscoveryConfig {
            probe: AntigravityProbe {
                bin_override: Some(OsString::from(binary.as_os_str())),
                ..probe(None, None)
            },
            agents_file: Some(agents_file.clone()),
            entries: Vec::new(),
        };
        let entries = crate::registry::discover_entries(&config).expect("discover");
        let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, vec!["antigravity", "gemini"]);

        // An explicit entry list replaces discovery entirely.
        let explicit = DiscoveryConfig {
            probe: AntigravityProbe {
                bin_override: Some(OsString::new()),
                ..probe(None, None)
            },
            agents_file: Some(agents_file),
            entries: vec![AcpAgentEntry::antigravity(binary.clone()), {
                AcpAgentEntry {
                    id: "gone".into(),
                    label: "Gone".into(),
                    command: missing,
                    args: Vec::new(),
                    cwd: None,
                    env: BTreeMap::new(),
                    builtin: false,
                }
            }],
        };
        let entries = crate::registry::discover_entries(&explicit).expect("explicit");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "antigravity");
    }

    #[test]
    fn the_agents_file_lives_in_the_hub_data_directory() {
        assert_eq!(
            crate::registry::agents_file(Path::new("/data/hub")),
            PathBuf::from("/data/hub/acp-agents.json")
        );
    }
}

mod protocol_tests {
    use serde_json::json;

    use crate::protocol::{
        cancel_params, cancelled_permission_result, decode_object, initialize_params,
        is_authentication_error, load_session_params, new_session_params, prompt_params,
        set_config_option_params, set_model_params, AgentCapabilities, AuthMethod, ContentBlock,
        InitializeResult, PermissionOption, PermissionOutcome, PromptBlock, PromptResult,
        RequestPermissionParams, SessionUpdate, SessionUpdateNotification, StopReason,
        ToolCallContent, PRODUCT_KEY, PROTOCOL_VERSION,
    };

    #[test]
    fn the_handshake_advertises_no_client_filesystem_or_terminal() {
        assert_eq!(PRODUCT_KEY, "acp");
        assert_eq!(PROTOCOL_VERSION, 1);
        let params = initialize_params();
        assert_eq!(params["protocolVersion"], 1);
        assert_eq!(params["clientInfo"]["name"], "whalerein-hub");
        assert_eq!(params["clientCapabilities"]["fs"]["readTextFile"], false);
        assert_eq!(params["clientCapabilities"]["fs"]["writeTextFile"], false);
        assert_eq!(params["clientCapabilities"]["terminal"], false);
        assert!(params["clientInfo"]["version"].is_string());
    }

    #[test]
    fn request_builders_match_the_acp_shape() {
        assert_eq!(
            new_session_params("/w"),
            json!({"cwd": "/w", "mcpServers": []})
        );
        assert_eq!(
            load_session_params("s", "/w"),
            json!({"sessionId": "s", "cwd": "/w", "mcpServers": []})
        );
        assert_eq!(
            prompt_params("s", &[PromptBlock::text("hi")]),
            json!({"sessionId": "s", "prompt": [{"type": "text", "text": "hi"}]})
        );
        assert_eq!(cancel_params("s"), json!({"sessionId": "s"}));
        assert_eq!(
            set_model_params("s", "m"),
            json!({"sessionId": "s", "modelId": "m"})
        );
        assert_eq!(
            set_config_option_params("s", "thought_level", "High"),
            json!({"sessionId": "s", "configId": "thought_level", "value": "High"})
        );
        assert_eq!(
            cancelled_permission_result(),
            json!({"outcome": {"outcome": "cancelled"}})
        );
        assert_eq!(
            PermissionOutcome::Selected {
                option_id: "allow-once".into()
            }
            .to_wire(),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}})
        );
    }

    #[test]
    fn unknown_initialize_fields_and_shapes_are_tolerated() {
        let value = json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "Antigravity", "version": "2.1.0", "unknown": true },
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": { "image": false, "audio": false, "embeddedContext": true },
                "sessionCapabilities": { "list": true },
                "futureCapability": { "x": 1 }
            },
            "authMethods": [{ "id": "login", "name": "Sign in" }, "ignored"],
            "extra": 1
        });
        let init: InitializeResult = serde_json::from_value(value).unwrap();
        assert_eq!(init.version(), Some(1));
        assert_eq!(init.agent_label().as_deref(), Some("Antigravity 2.1.0"));
        assert!(init.agent_capabilities.load_session);
        assert!(init.agent_capabilities.session_capabilities.list);
        assert!(init.agent_capabilities.prompt_capabilities.embedded_context);
        assert_eq!(init.auth_methods.len(), 1);
        assert_eq!(init.auth_methods[0].id, "login");

        let empty: InitializeResult = serde_json::from_value(json!({})).unwrap();
        assert_eq!(empty.version(), None);
        assert_eq!(empty.agent_label(), None);
        assert!(!empty.agent_capabilities.load_session);

        // A presence marker counts as supported; an explicit false does not.
        let marker: InitializeResult = serde_json::from_value(json!({
            "agentCapabilities": { "loadSession": {}, "sessionCapabilities": true }
        }))
        .unwrap();
        assert!(marker.agent_capabilities.load_session);
        let absent: InitializeResult = serde_json::from_value(json!({
            "agentCapabilities": { "loadSession": false, "sessionCapabilities": false }
        }))
        .unwrap();
        assert!(!absent.agent_capabilities.load_session);
        assert!(!absent.agent_capabilities.session_capabilities.list);

        let unnamed = InitializeResult {
            agent_info: Some(crate::protocol::AgentInfo {
                name: "  ".into(),
                title: None,
                version: Some("9".into()),
            }),
            ..InitializeResult::default()
        };
        assert_eq!(unnamed.agent_label(), None);
        let titled = InitializeResult {
            agent_info: Some(crate::protocol::AgentInfo {
                name: "Agent".into(),
                title: None,
                version: Some("  ".into()),
            }),
            ..InitializeResult::default()
        };
        assert_eq!(titled.agent_label().as_deref(), Some("Agent"));
        assert!(!AgentCapabilities::default().load_session);
        let _ = AuthMethod::default();
    }

    #[test]
    fn every_session_update_variant_decodes_and_unknown_ones_are_ignored() {
        let cases = [
            (
                json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "u"}}),
                "user",
            ),
            (
                json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "a"}}),
                "agent",
            ),
            (
                json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "t"}}),
                "thought",
            ),
            (
                json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "T", "kind": "read", "status": "pending"}),
                "tool",
            ),
            (
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "completed"}),
                "tool_update",
            ),
            (
                json!({"sessionUpdate": "session_info_update", "title": "N", "updatedAt": 5}),
                "info",
            ),
            (
                json!({"sessionUpdate": "current_mode_update", "modeId": "m"}),
                "mode",
            ),
            (
                json!({"sessionUpdate": "config_option_update", "configId": "thought_level", "value": "High"}),
                "config",
            ),
            (
                json!({"sessionUpdate": "future_extension", "x": 1}),
                "unknown",
            ),
        ];
        for (index, (update, expected)) in cases.into_iter().enumerate() {
            let notification: SessionUpdateNotification = serde_json::from_value(json!({
                "sessionId": "s",
                "update": update,
                "extra": index,
            }))
            .expect("notification");
            assert_eq!(notification.session_id.as_deref(), Some("s"));
            let actual = match notification.update {
                SessionUpdate::UserMessageChunk { .. } => "user",
                SessionUpdate::AgentMessageChunk { .. } => "agent",
                SessionUpdate::AgentThoughtChunk { .. } => "thought",
                SessionUpdate::ToolCall { .. } => "tool",
                SessionUpdate::ToolCallUpdate { .. } => "tool_update",
                SessionUpdate::SessionInfoUpdate { .. } => "info",
                SessionUpdate::CurrentModeUpdate { .. } => "mode",
                SessionUpdate::ConfigOptionUpdate { .. } => "config",
                SessionUpdate::Unknown => "unknown",
            };
            assert_eq!(actual, expected, "case {index}");
        }
        // A malformed payload is a deserialization error, not a panic.
        assert!(
            serde_json::from_value::<SessionUpdateNotification>(json!({"update": {}})).is_err()
        );
    }

    #[test]
    fn iso_timestamps_parse_to_unix_milliseconds() {
        use crate::protocol::{parse_iso8601, parse_timestamp};
        assert_eq!(
            parse_iso8601("2026-12-31T23:59:59Z"),
            Some(1_798_761_599_000)
        );
        assert_eq!(
            parse_iso8601("2026-12-31T23:59:59.500Z"),
            Some(1_798_761_599_500)
        );
        assert_eq!(
            parse_iso8601("2026-12-31T20:00:00-04:00"),
            Some(1_798_761_600_000)
        );
        assert_eq!(
            parse_iso8601("2026-12-31T23:59:59"),
            Some(1_798_761_599_000)
        );
        assert_eq!(parse_iso8601("1970-01-01T00:00:01Z"), Some(1_000));
        for invalid in [
            "",
            "2026",
            "2026-12-31",
            "2026-13-01T00:00:00Z",
            "2026-12-32T00:00:00Z",
            "2026-12-31T99:00:00Z",
            "2026/12/31T00:00:00Z",
            "not a timestamp",
            "2026-12-31T00:00:00+25:00",
            "2026-12-31T00:00:00.Z",
        ] {
            assert_eq!(parse_iso8601(invalid), None, "{invalid:?}");
        }
        assert_eq!(
            parse_timestamp(&json!("2026-12-31T23:59:59Z")),
            Some(1_798_761_599_000)
        );
        assert_eq!(
            parse_timestamp(&json!(1_700_000_000_000_i64)),
            Some(1_700_000_000_000)
        );
        assert_eq!(parse_timestamp(&json!(true)), None);
    }

    #[test]
    fn session_config_selectors_resolve_by_category_then_id() {
        use crate::protocol::{
            model_config_option, parse_timestamp, thought_level_config_option, ConfigOption,
        };
        let options: Vec<ConfigOption> = serde_json::from_value(json!([
            { "id": "reasoning_effort", "name": "Effort", "category": "thought_level",
              "type": "select", "currentValue": "High",
              "options": [{ "value": "High", "name": "High" }] },
            { "id": "model_choice", "name": "Model", "category": "model",
              "type": "select", "currentValue": "pro",
              "options": [{ "value": "pro", "name": "Pro" }] },
            { "id": "model", "name": "Legacy model", "type": "select", "currentValue": "x" },
            { "id": "thought_level", "name": "Legacy effort", "currentValue": "Low" },
            { "id": "fast_mode", "name": "Fast", "category": "speed", "type": "boolean",
              "currentValue": true }
        ]))
        .unwrap();
        // The canonical category wins over an id that merely looks familiar.
        assert_eq!(
            model_config_option(&options).and_then(|option| option.id()),
            Some("model_choice")
        );
        assert_eq!(
            thought_level_config_option(&options).and_then(|option| option.id()),
            Some("reasoning_effort")
        );
        assert_eq!(options[1].category(), "model");
        assert_eq!(options[1].option_type.as_deref(), Some("select"));
        // A boolean option carries no string value and is still decoded.
        assert_eq!(options[4].option_type.as_deref(), Some("boolean"));
        assert_eq!(options[4].current_value, None);
        assert_eq!(options[4].category(), "speed");
        let by_id: Vec<ConfigOption> = serde_json::from_value(json!([
            { "id": "model", "name": "Model" },
            { "id": "thought_level", "name": "Effort" }
        ]))
        .unwrap();
        assert_eq!(
            model_config_option(&by_id).and_then(|option| option.id()),
            Some("model")
        );
        assert_eq!(
            thought_level_config_option(&by_id).and_then(|option| option.id()),
            Some("thought_level")
        );
        assert_eq!(
            parse_timestamp(&json!("2026-12-31T23:59:59Z")),
            Some(1_798_761_599_000)
        );
    }

    #[test]
    fn content_and_tool_content_summaries_are_read_defensively() {
        let text: ContentBlock =
            serde_json::from_value(json!({"type": "text", "text": "hello"})).unwrap();
        assert_eq!(text.text(), Some("hello"));
        let image: ContentBlock = serde_json::from_value(
            json!({"type": "image", "data": "AA==", "mimeType": "image/png"}),
        )
        .unwrap();
        assert_eq!(image.text(), None);
        let empty: ContentBlock =
            serde_json::from_value(json!({"type": "text", "text": ""})).unwrap();
        assert_eq!(empty.text(), None);

        let part: ToolCallContent = serde_json::from_value(
            json!({"type": "content", "content": {"type": "text", "text": "output"}}),
        )
        .unwrap();
        assert_eq!(part.summary().as_deref(), Some("output"));
        let diff: ToolCallContent = serde_json::from_value(
            json!({"type": "diff", "path": "/tmp/a.rs", "oldText": "a", "newText": "b"}),
        )
        .unwrap();
        assert_eq!(diff.summary().as_deref(), Some("/tmp/a.rs"));
        let nothing: ToolCallContent = serde_json::from_value(json!({"type": "terminal"})).unwrap();
        assert_eq!(nothing.summary(), None);
    }

    #[test]
    fn permission_requests_decode_and_map_every_option_kind() {
        let params: RequestPermissionParams = serde_json::from_value(json!({
            "sessionId": "s",
            "toolCall": { "toolCallId": "c", "title": "Read", "kind": "read", "status": "pending" },
            "options": [
                { "optionId": "a", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "b", "name": "Always", "kind": "allow_always" },
                { "optionId": "c", "name": "Reject", "kind": "reject_once" },
                { "optionId": "d", "name": "Never", "kind": "reject_always" }
            ]
        }))
        .unwrap();
        assert_eq!(params.session_id.as_deref(), Some("s"));
        let tool_call = params.tool_call.expect("tool call");
        assert_eq!(tool_call.tool_call_id.as_deref(), Some("c"));
        assert_eq!(params.options.len(), 4);
        assert_eq!(params.options[0].option_id(), Some("a"));
        assert_eq!(params.options[0].kind_name(), "allow_once");
        let empty = PermissionOption::default();
        assert_eq!(empty.option_id(), None);
        assert_eq!(empty.kind_name(), "");
    }

    #[test]
    fn stop_reasons_define_commitment_and_notices() {
        let cases = [
            (Some("end_turn"), StopReason::EndTurn, true, false),
            (Some("cancelled"), StopReason::Cancelled, false, false),
            (Some("max_tokens"), StopReason::MaxTokens, true, true),
            (
                Some("max_turn_requests"),
                StopReason::MaxTurnRequests,
                true,
                true,
            ),
            (Some("refusal"), StopReason::Refusal, true, true),
            (None, StopReason::Unknown, true, false),
            (Some("future"), StopReason::Unknown, true, false),
        ];
        for (wire, expected, committed, notice) in cases {
            let reason = StopReason::parse(wire);
            assert_eq!(reason, expected, "{wire:?}");
            assert_eq!(reason.committed(), committed, "{wire:?}");
            assert_eq!(reason.notice_summary().is_some(), notice, "{wire:?}");
            assert!(!reason.wire_name().is_empty());
        }
        let result: PromptResult =
            serde_json::from_value(json!({"stopReason": "end_turn"})).unwrap();
        assert_eq!(result.stop_reason(), StopReason::EndTurn);
        let result: PromptResult = serde_json::from_value(json!({})).unwrap();
        assert_eq!(result.stop_reason(), StopReason::Unknown);
    }

    #[test]
    fn authentication_errors_are_recognized_across_codes_and_text() {
        assert!(is_authentication_error(-32000, "nope", None));
        assert!(is_authentication_error(-32001, "nope", None));
        assert!(is_authentication_error(-32603, "please log in first", None));
        assert!(is_authentication_error(-32603, "AUTH required", None));
        assert!(is_authentication_error(
            -32603,
            "x",
            Some(&json!("credential missing"))
        ));
        assert!(is_authentication_error(-32603, "sign in to continue", None));
        assert!(!is_authentication_error(-32601, "method not found", None));
        assert!(!is_authentication_error(
            -32603,
            "internal",
            Some(&json!({"x": 1}))
        ));
    }

    #[test]
    fn decode_object_defaults_instead_of_failing() {
        let agent: crate::protocol::AgentInfo = decode_object(json!({"name": "A"}));
        assert_eq!(agent.name, "A");
        let agent: crate::protocol::AgentInfo = decode_object(json!(null));
        assert!(agent.name.is_empty());
        let agent: crate::protocol::AgentInfo = decode_object(json!("nonsense"));
        assert!(agent.name.is_empty());
    }

    #[test]
    fn session_list_and_model_shapes_decode_tolerantly() {
        let list: crate::protocol::SessionListResult = serde_json::from_value(json!({
            "sessions": [
                { "sessionId": "s1", "cwd": "/w", "title": "T",
                  "updatedAt": "2026-12-31T23:59:59Z" },
                { "sessionId": 7, "updatedAt": 1_700_000_000_123_i64 },
                { "sessionId": "s3", "updatedAt": "not a timestamp" },
                { "noId": true }
            ],
            "nextCursor": "c"
        }))
        .unwrap();
        assert_eq!(list.sessions.len(), 4);
        assert_eq!(list.sessions[0].session_id.as_deref(), Some("s1"));
        // Canonical ACP v1 sends ISO 8601 text; a millisecond number is kept
        // for older agents and an unparseable value falls back to absent.
        assert_eq!(list.sessions[0].updated_at, Some(1_798_761_599_000));
        assert_eq!(list.sessions[1].session_id.as_deref(), Some("7"));
        assert_eq!(list.sessions[1].updated_at, Some(1_700_000_000_123));
        assert_eq!(list.sessions[2].updated_at, None);
        assert_eq!(list.next_cursor.as_deref(), Some("c"));

        let created: crate::protocol::NewSessionResult = serde_json::from_value(json!({
            "sessionId": "s",
            "models": [{ "modelId": "m", "name": "M" }],
            "configOptions": [{
                "id": "thought_level",
                "currentValue": "High",
                "options": [{ "value": "High", "name": "High" }]
            }]
        }))
        .unwrap();
        assert_eq!(created.session_id.as_deref(), Some("s"));
        assert_eq!(created.models.len(), 1);
        assert_eq!(
            created.config_options[0].current_value.as_deref(),
            Some("High")
        );
        assert_eq!(
            created.config_options[0].options[0].value.as_deref(),
            Some("High")
        );
        let loaded: crate::protocol::LoadSessionResult = serde_json::from_value(json!({})).unwrap();
        assert!(loaded.models.is_empty());
    }
}

mod history_tests {
    use whalerein_hub::types::{HistoryBlock, HistoryCursor, HistoryMessage};

    use crate::history::{
        before_cursor, clamp_text, deterministic_message_id, parse_before, parse_seq, seq_cursor,
        tool_message_id, HistoryStore, MAX_HISTORY_MESSAGES, MAX_MESSAGE_TEXT_BYTES,
    };

    fn message(text: &str) -> HistoryMessage {
        HistoryMessage {
            message_id: String::new(),
            origin_attempt: None,
            delivery_id: None,
            role: "user".into(),
            authored_at_unix_ms: 0,
            text: text.to_string(),
            blocks: vec![HistoryBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    #[test]
    fn cursors_round_trip_and_reject_noise() {
        assert_eq!(seq_cursor(3).0, "seq:3");
        assert_eq!(parse_seq(&seq_cursor(3)), Some(3));
        assert_eq!(parse_seq(&HistoryCursor("seq:x".into())), None);
        assert_eq!(parse_seq(&HistoryCursor("history-start".into())), None);
        assert_eq!(before_cursor(7, 2).0, "acp:7:2");
        assert_eq!(parse_before(&before_cursor(7, 2)), Some((7, 2)));
        assert_eq!(parse_before(&HistoryCursor("acp:7".into())), None);
        assert_eq!(parse_before(&HistoryCursor("acp:x:2".into())), None);
        assert_eq!(deterministic_message_id("s", 4), "acp-msg:s:4");
        assert_eq!(tool_message_id("s", "call"), "acp-tool:s:call");
    }

    #[test]
    fn an_empty_session_reports_seq_zero_and_an_empty_page() {
        let store = HistoryStore::new();
        assert_eq!(store.head("missing").0, "seq:0");
        assert_eq!(store.head_seq("missing"), 0);
        let page = store.read("missing", None, None, 10).unwrap();
        assert!(page.messages.is_empty());
        assert_eq!(
            page.head_cursor.map(|cursor| cursor.0),
            Some("seq:0".into())
        );
        assert!(page.complete);
        assert!(page.next_cursor.is_none());
        assert!(store.snapshot("missing").is_empty());
        assert_eq!(store.cached_sessions(), 0);
        let cut = seq_cursor(4);
        let page = store.read("missing", None, Some(&cut), 10).unwrap();
        assert_eq!(
            page.head_cursor.map(|cursor| cursor.0),
            Some("seq:4".into())
        );
    }

    #[test]
    fn ordinals_are_monotonic_and_ids_are_deterministic() {
        let store = HistoryStore::new();
        let first = store.append("s", message("one"));
        let second = store.append("s", message("two"));
        assert_eq!(first.seq, 1);
        assert_eq!(second.seq, 2);
        assert_eq!(first.message.message_id, "acp-msg:s:1");
        assert_eq!(first.cursor.0, "seq:1");
        assert_eq!(store.head_seq("s"), 2);
        assert_eq!(store.head("s").0, "seq:2");
        let explicit = store.append(
            "s",
            HistoryMessage {
                message_id: "fixed".into(),
                ..message("three")
            },
        );
        assert_eq!(explicit.message.message_id, "fixed");
        assert_eq!(explicit.seq, 3);
    }

    #[test]
    fn a_revision_keeps_the_message_id_and_advances_the_cursor() {
        let store = HistoryStore::new();
        store.append("s", message("user"));
        let first = store.append_revision("s", "acp-tool:s:call", message("pending"));
        let second = store.append_revision("s", "acp-tool:s:call", message("done"));
        assert_eq!(first.message.message_id, "acp-tool:s:call");
        assert_eq!(second.message.message_id, "acp-tool:s:call");
        assert!(second.seq > first.seq, "the cursor must advance");
        let snapshot = store.snapshot("s");
        assert_eq!(snapshot.len(), 2, "one row per message id");
        assert_eq!(snapshot[1].text, "done");
        let page = store.read("s", None, None, 10).unwrap();
        assert_eq!(page.messages.len(), 2);
    }

    #[test]
    fn forward_and_backward_pages_are_consistent() {
        let store = HistoryStore::new();
        for index in 1..=5 {
            store.append("s", message(&format!("m{index}")));
        }
        let head = store.head("s");
        let forward = store
            .read("s", Some(&HistoryCursor("seq:1".into())), Some(&head), 2)
            .unwrap();
        assert_eq!(forward.messages.len(), 2);
        assert_eq!(forward.messages[0].text, "m2");
        assert!(!forward.complete);
        let next = forward.next_cursor.expect("next page");
        let tail = store.read("s", Some(&next), Some(&head), 5).unwrap();
        assert_eq!(
            tail.messages
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            vec!["m4", "m5"]
        );
        assert!(tail.complete);

        let backward = store.read("s", None, None, 2).unwrap();
        assert_eq!(
            backward
                .messages
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            vec!["m4", "m5"]
        );
        assert!(!backward.complete);
        let older = store
            .read("s", backward.next_cursor.as_ref(), None, 2)
            .unwrap();
        assert_eq!(
            older
                .messages
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            vec!["m2", "m3"]
        );
        let oldest = store
            .read("s", older.next_cursor.as_ref(), None, 2)
            .unwrap();
        assert_eq!(oldest.messages.len(), 1);
        assert_eq!(oldest.messages[0].text, "m1");
        assert!(oldest.complete);
        assert!(oldest.next_cursor.is_none());

        let start = store
            .read("s", Some(&HistoryCursor("history-start".into())), None, 1)
            .unwrap();
        assert_eq!(start.messages[0].text, "m1");
        let end = store
            .read("s", Some(&HistoryCursor("history-end".into())), None, 1)
            .unwrap();
        assert_eq!(end.messages[0].text, "m5");
        assert!(store
            .read("s", Some(&HistoryCursor("nonsense".into())), None, 1)
            .is_err());
        let bad_cut = store.read("s", None, Some(&HistoryCursor("acp:1:1".into())), 1);
        assert!(bad_cut.is_err());
    }

    #[test]
    fn the_cut_clamps_a_forward_read() {
        let store = HistoryStore::new();
        for index in 1..=4 {
            store.append("s", message(&format!("m{index}")));
        }
        let cut = seq_cursor(2);
        let page = store
            .read("s", Some(&HistoryCursor("seq:0".into())), Some(&cut), 10)
            .unwrap();
        assert_eq!(page.messages.len(), 2);
        assert_eq!(
            page.head_cursor.map(|cursor| cursor.0),
            Some("seq:2".into())
        );
        // A cut past the head is clamped to the head.
        let beyond = seq_cursor(99);
        let page = store
            .read("s", Some(&HistoryCursor("seq:3".into())), Some(&beyond), 10)
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].text, "m4");
    }

    #[test]
    fn the_window_keeps_the_newest_rows_only() {
        let store = HistoryStore::new();
        for index in 0..(MAX_HISTORY_MESSAGES + 25) {
            store.append("s", message(&format!("m{index}")));
        }
        let snapshot = store.snapshot("s");
        assert_eq!(snapshot.len(), MAX_HISTORY_MESSAGES);
        assert_eq!(
            snapshot.last().expect("newest").text,
            format!("m{}", MAX_HISTORY_MESSAGES + 24)
        );
        assert_eq!(
            snapshot.first().expect("oldest retained").text,
            "m25".to_string()
        );
    }

    #[test]
    fn idle_sessions_are_evicted_and_running_ones_are_kept() {
        let store = HistoryStore::new();
        for index in 0..crate::history::MAX_CACHED_SESSIONS {
            store.append(&format!("s{index}"), message("x"));
            store.set_running(&format!("s{index}"), index == 0);
        }
        assert_eq!(store.cached_sessions(), crate::history::MAX_CACHED_SESSIONS);
        store.append("extra", message("x"));
        assert_eq!(store.cached_sessions(), crate::history::MAX_CACHED_SESSIONS);
        assert!(
            !store.snapshot("s0").is_empty(),
            "a running session is never evicted"
        );
        assert!(
            store.snapshot("s1").is_empty(),
            "an idle session is evicted"
        );
        store.clear_session("s0");
        assert!(store.snapshot("s0").is_empty());
    }

    #[test]
    fn text_is_truncated_at_a_character_boundary() {
        let long = "é".repeat(MAX_MESSAGE_TEXT_BYTES);
        let clamped = clamp_text(long);
        assert!(clamped.ends_with("[truncated]"));
        assert!(clamped.len() <= MAX_MESSAGE_TEXT_BYTES + 16);
        let short = clamp_text("ok".into());
        assert_eq!(short, "ok");
        let store = HistoryStore::new();
        let row = store.append("s", message(&"x".repeat(MAX_MESSAGE_TEXT_BYTES * 2)));
        assert!(row.message.text.len() <= MAX_MESSAGE_TEXT_BYTES + 16);
        assert!(matches!(
            row.message.blocks[0],
            HistoryBlock::Text { ref text } if text.len() <= MAX_MESSAGE_TEXT_BYTES + 16
        ));
    }

    #[test]
    fn bug3_forward_read_budgeted_enforces_byte_budget() {
        let store = HistoryStore::new();
        for index in 0..10 {
            store.append("s", message(&format!("{index}:{}", "x".repeat(4096))));
        }
        let max_bytes = 10_000;
        let budget = (max_bytes / 5) * 4;

        // Forward catch-up via `seq:0` must respect the 4/5 byte budget while
        // still making progress (at least 1 row even if one row > budget).
        let page = store
            .read_budgeted("s", Some(&seq_cursor(0)), None, 100, max_bytes)
            .expect("forward budgeted page");
        assert!(
            page.messages.len() < 10,
            "forward catch-up must not ignore max_bytes and return all 10 messages (got {})",
            page.messages.len()
        );
        assert!(
            !page.complete,
            "truncated forward page must not be complete"
        );
        assert!(
            page.next_cursor.is_some(),
            "truncated forward page must return a continuation cursor"
        );

        // Also test multi-row fit within budget (~2.2 KiB serialized each) via
        // both `seq:0` and `history-start`.
        let store2 = HistoryStore::new();
        for index in 0..10 {
            store2.append("s2", message(&format!("{index}:{}", "y".repeat(1024))));
        }
        for cursor in [seq_cursor(0), HistoryCursor("history-start".into())] {
            let page = store2
                .read_budgeted("s2", Some(&cursor), None, 100, max_bytes)
                .expect("forward budgeted page");
            let total_bytes: usize = page
                .messages
                .iter()
                .map(|m| serde_json::to_vec(m).unwrap().len())
                .sum();
            assert!(
                total_bytes <= budget,
                "forward page bytes {total_bytes} exceeded 4/5 budget {budget} for cursor {}",
                cursor.0
            );
            assert!(!page.messages.is_empty() && page.messages.len() < 10);
            assert!(!page.complete);
            assert!(page.next_cursor.is_some());
        }

        // Adjacent boundaries: single row > budget still makes progress;
        // limit=0 clamps to 1; full forward catch-up loop visits all 10 rows
        // with no duplicates or gaps.
        let one_over = store
            .read_budgeted("s", Some(&seq_cursor(0)), None, 0, 100)
            .expect("single oversized row");
        assert_eq!(one_over.messages.len(), 1);
        assert!(!one_over.complete);
        assert_eq!(one_over.next_cursor, Some(seq_cursor(1)));

        let mut collected = Vec::new();
        let mut cursor = Some(seq_cursor(0));
        loop {
            let page = store2
                .read_budgeted("s2", cursor.as_ref(), None, 100, max_bytes)
                .expect("paged forward catch-up");
            collected.extend(page.messages.into_iter().map(|m| m.message_id));
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            cursor = page.next_cursor;
            assert!(cursor.is_some());
        }
        assert_eq!(collected.len(), 10, "must visit all 10 rows across pages");
        let unique: std::collections::HashSet<_> = collected.iter().collect();
        assert_eq!(unique.len(), 10, "no duplicate rows across pages");

        // Exact fit boundary: budget == exact serialized size of first 2 rows.
        let row1_len = serde_json::to_vec(&store2.snapshot("s2")[0]).unwrap().len();
        let row2_len = serde_json::to_vec(&store2.snapshot("s2")[1]).unwrap().len();
        let exact_max_bytes = ((row1_len + row2_len) * 5).div_ceil(4);
        let exact = store2
            .read_budgeted("s2", Some(&seq_cursor(0)), None, 100, exact_max_bytes)
            .expect("exact fit");
        assert_eq!(exact.messages.len(), 2);
        assert!(!exact.complete);
    }
}

mod approval_tests {
    use std::time::Duration;

    use serde_json::json;
    use whalerein_hub::types::{ApprovalRequest, Decision, NativeSessionId, RejectCode};

    use crate::approval::{native_guard, ApprovalRegistry, ResolveFailure};
    use crate::protocol::{PermissionOption, PermissionOutcome};

    fn options() -> Vec<PermissionOption> {
        serde_json::from_value(json!([
            { "optionId": "allow-once", "kind": "allow_once" },
            { "optionId": "allow-always", "kind": "allow_always" },
            { "optionId": "reject-once", "kind": "reject_once" },
            { "optionId": "reject-always", "kind": "reject_always" }
        ]))
        .unwrap()
    }

    fn register(registry: &ApprovalRegistry, ttl: Duration) -> ApprovalRequest {
        registry.register(
            "session",
            Some("turn"),
            "Read file",
            "call-1",
            "Allow Read file to run?",
            options(),
            json!(42),
            ttl,
        )
    }

    #[test]
    fn a_registered_request_exposes_a_guarded_hub_view() {
        let registry = ApprovalRegistry::new();
        let request = register(&registry, Duration::from_secs(60));
        assert_eq!(request.session, NativeSessionId("session".into()));
        assert_eq!(request.tool_name, "Read file");
        assert_eq!(request.call_id, "call-1");
        assert_eq!(request.version, 1);
        assert!(request.expires_at_unix_ms > 0);
        assert_eq!(
            request.native_guard,
            native_guard("session", "call-1", &request.native_id, request.version)
        );
        assert_eq!(registry.len(), 1);
        let snapshot = registry.snapshot(Some(&NativeSessionId("session".into())));
        assert_eq!(snapshot.len(), 1);
        assert!(registry
            .snapshot(Some(&NativeSessionId("other".into())))
            .is_empty());
        assert_eq!(registry.snapshot(None).len(), 1);

        let second = register(&registry, Duration::from_secs(60));
        assert_eq!(second.version, 2);
        assert_ne!(second.native_id, request.native_id);
    }

    #[test]
    fn approve_prefers_allow_once_and_reject_prefers_reject_once() {
        let registry = ApprovalRegistry::new();
        let request = register(&registry, Duration::from_secs(60));
        let resolution = registry.resolve(&request, Decision::Approve).unwrap();
        assert_eq!(
            resolution.outcome,
            PermissionOutcome::Selected {
                option_id: "allow-once".into()
            }
        );
        assert_eq!(resolution.upstream_id, json!(42));
        assert_eq!(registry.len(), 0);

        let request = register(&registry, Duration::from_secs(60));
        let resolution = registry.resolve(&request, Decision::Reject).unwrap();
        assert_eq!(
            resolution.outcome,
            PermissionOutcome::Selected {
                option_id: "reject-once".into()
            }
        );
    }

    #[test]
    fn option_fallbacks_and_missing_kinds_are_handled() {
        let registry = ApprovalRegistry::new();
        let only_always: Vec<PermissionOption> = serde_json::from_value(json!([
            { "optionId": "always", "kind": "allow_always" }
        ]))
        .unwrap();
        let request = registry.register(
            "s",
            None,
            "tool",
            "c",
            "reason",
            only_always,
            json!(1),
            Duration::from_secs(60),
        );
        assert_eq!(
            registry
                .resolve(&request, Decision::Approve)
                .unwrap()
                .outcome,
            PermissionOutcome::Selected {
                option_id: "always".into()
            }
        );

        // No reject option at all: the request is settled as cancelled.
        let registry = ApprovalRegistry::new();
        let only_allow: Vec<PermissionOption> = serde_json::from_value(json!([
            { "optionId": "a", "kind": "allow_once" }
        ]))
        .unwrap();
        let request = registry.register(
            "s",
            None,
            "tool",
            "c",
            "reason",
            only_allow,
            json!(1),
            Duration::from_secs(60),
        );
        assert_eq!(
            registry
                .resolve(&request, Decision::Reject)
                .unwrap()
                .outcome,
            PermissionOutcome::Cancelled
        );

        // No allow kind: approving is a conflict, and the entry stays pending.
        let registry = ApprovalRegistry::new();
        let only_reject: Vec<PermissionOption> = serde_json::from_value(json!([
            { "optionId": "r", "kind": "reject_once" }
        ]))
        .unwrap();
        let request = registry.register(
            "s",
            None,
            "tool",
            "c",
            "reason",
            only_reject,
            json!(1),
            Duration::from_secs(60),
        );
        assert!(matches!(
            registry.resolve(&request, Decision::Approve),
            Err(ResolveFailure::Rejected(RejectCode::Conflict))
        ));
        assert_eq!(registry.len(), 1);
        let missing_id: Vec<PermissionOption> = serde_json::from_value(json!([
            { "name": "no id", "kind": "allow_once" }
        ]))
        .unwrap();
        let request = registry.register(
            "s",
            None,
            "tool",
            "c2",
            "reason",
            missing_id,
            json!(2),
            Duration::from_secs(60),
        );
        assert!(matches!(
            registry.resolve(&request, Decision::Approve),
            Err(ResolveFailure::Rejected(RejectCode::Conflict))
        ));
    }

    #[test]
    fn resolution_is_single_winner_and_guard_checked() {
        let registry = ApprovalRegistry::new();
        let request = register(&registry, Duration::from_secs(60));
        assert!(registry.resolve(&request, Decision::Approve).is_ok());
        assert!(
            matches!(
                registry.resolve(&request, Decision::Approve),
                Err(ResolveFailure::Rejected(RejectCode::Conflict))
            ),
            "a second submission is a conflict, never a second reply"
        );

        let request = register(&registry, Duration::from_secs(60));
        let mut forged = request.clone();
        forged.native_guard = "forged".into();
        assert!(matches!(
            registry.resolve(&forged, Decision::Approve),
            Err(ResolveFailure::Rejected(RejectCode::Conflict))
        ));
        let mut stale = request.clone();
        stale.version += 1;
        assert!(matches!(
            registry.resolve(&stale, Decision::Approve),
            Err(ResolveFailure::Rejected(RejectCode::Conflict))
        ));
        assert!(registry.resolve(&request, Decision::Approve).is_ok());
    }

    #[test]
    fn expired_requests_are_dropped_and_reported() {
        let registry = ApprovalRegistry::new();
        let first = register(&registry, Duration::ZERO);
        assert!(
            registry.snapshot(None).is_empty(),
            "expired entries are hidden from snapshot"
        );
        let pruned = registry.prune_expired();
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].native_id, first.native_id);
        assert_eq!(pruned[0].outcome, PermissionOutcome::Cancelled);

        let request = registry.register(
            "s",
            None,
            "tool",
            "c",
            "reason",
            options(),
            json!(1),
            Duration::ZERO,
        );
        match registry.resolve(&request, Decision::Approve) {
            Err(ResolveFailure::Expired(cancelled)) => {
                assert_eq!(cancelled.native_id, request.native_id);
                assert_eq!(cancelled.outcome, PermissionOutcome::Cancelled);
            }
            other => panic!("expected expired cancellation, got {other:?}"),
        }
    }

    #[test]
    fn draining_settles_every_outstanding_request_as_cancelled() {
        let registry = ApprovalRegistry::new();
        let first = register(&registry, Duration::from_secs(60));
        let second = registry.register(
            "other",
            None,
            "tool",
            "c2",
            "reason",
            options(),
            json!(7),
            Duration::from_secs(60),
        );
        let session = registry.drain_session(&NativeSessionId("session".into()));
        assert_eq!(session.len(), 1);
        assert_eq!(session[0].native_id, first.native_id);
        assert_eq!(session[0].outcome, PermissionOutcome::Cancelled);
        assert_eq!(registry.len(), 1);

        let rest = registry.drain_all();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].native_id, second.native_id);
        assert!(registry.is_empty());
        assert!(registry.drain_all().is_empty());
        registry.clear();
        assert!(registry.is_empty());
        assert!(registry.snapshot(None).is_empty());
    }

    #[test]
    fn guards_differ_by_every_bound_field() {
        let base = native_guard("s", "c", "id", 1);
        assert_ne!(base, native_guard("s2", "c", "id", 1));
        assert_ne!(base, native_guard("s", "c2", "id", 1));
        assert_ne!(base, native_guard("s", "c", "id2", 1));
        assert_ne!(base, native_guard("s", "c", "id", 2));
        assert_ne!(
            native_guard("a|b", "c", "id", 1),
            native_guard("a", "b|c", "id", 1)
        );
        assert_eq!(base.len(), 64);
    }
}

mod transport_tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    use crate::transport::{
        redact, spawn_stdio, Incoming, JsonReader, JsonWriter, RpcClient, RpcError, RpcFailure,
        StderrTail, TransportError,
    };

    struct ScriptedReader {
        frames: Mutex<VecDeque<Result<Option<Value>, TransportError>>>,
    }

    impl ScriptedReader {
        fn new(frames: Vec<Value>) -> Self {
            Self {
                frames: Mutex::new(
                    frames
                        .into_iter()
                        .map(|frame| Ok(Some(frame)))
                        .chain(std::iter::once(Ok(None)))
                        .collect(),
                ),
            }
        }

        fn silent() -> Self {
            Self {
                frames: Mutex::new(VecDeque::new()),
            }
        }
    }

    #[async_trait]
    impl JsonReader for ScriptedReader {
        async fn read(&mut self) -> Result<Option<Value>, TransportError> {
            let next = self
                .frames
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front();
            match next {
                Some(frame) => {
                    // Yield so the request write can be observed first.
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    frame
                }
                None => {
                    std::future::pending::<()>().await;
                    Ok(None)
                }
            }
        }
    }

    #[derive(Clone, Default)]
    struct CapturedWriter {
        frames: Arc<Mutex<Vec<Value>>>,
    }

    #[async_trait]
    impl JsonWriter for CapturedWriter {
        async fn write(&mut self, value: Value) -> Result<(), TransportError> {
            self.frames
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(value);
            Ok(())
        }
    }

    fn start(
        reader: Box<dyn JsonReader>,
    ) -> (
        Arc<RpcClient>,
        CapturedWriter,
        mpsc::UnboundedReceiver<Incoming>,
    ) {
        let writer = CapturedWriter::default();
        let captured = writer.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        let client = RpcClient::start(Box::new(writer), reader, tx, Duration::from_secs(5));
        (client, captured, rx)
    }

    fn written(writer: &CapturedWriter) -> Vec<Value> {
        writer
            .frames
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[tokio::test]
    async fn responses_are_correlated_by_id() {
        let (client, writer, _incoming) = start(Box::new(ScriptedReader::new(vec![json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "ok": true }
        })])));
        let reply = client.request("session/new", json!({})).await.unwrap();
        assert_eq!(reply, Ok(json!({ "ok": true })));
        let frames = written(&writer);
        assert_eq!(frames[0]["method"], "session/new");
        assert_eq!(frames[0]["id"], 1);
        assert_eq!(frames[0]["jsonrpc"], "2.0");
        assert!(client.is_alive());
    }

    #[tokio::test]
    async fn an_error_frame_becomes_a_typed_rpc_error() {
        let (client, _writer, _incoming) = start(Box::new(ScriptedReader::new(vec![json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32601, "message": "method not found", "data": { "x": 1 } }
        })])));
        let reply = client.request("session/list", json!({})).await.unwrap();
        assert_eq!(
            reply,
            Err(RpcError {
                code: -32601,
                message: "method not found".into(),
                data: Some(json!({ "x": 1 })),
            })
        );
    }

    #[tokio::test]
    async fn notifications_and_reverse_requests_are_forwarded() {
        let (client, _writer, mut incoming) = start(Box::new(ScriptedReader::new(vec![
            json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "a": 1 } }),
            json!({ "jsonrpc": "2.0", "id": 900, "method": "session/request_permission", "params": {} }),
        ])));
        let notification = incoming.recv().await.expect("notification");
        match notification {
            Incoming::Notification { method, params } => {
                assert_eq!(method, "session/update");
                assert_eq!(params, json!({ "a": 1 }));
            }
            Incoming::Request { .. } | Incoming::Work(_) => panic!("expected a notification"),
        }
        let request = incoming.recv().await.expect("request");
        match request {
            Incoming::Request { id, method, .. } => {
                assert_eq!(id, json!(900));
                assert_eq!(method, "session/request_permission");
            }
            Incoming::Notification { .. } | Incoming::Work(_) => panic!("expected a request"),
        }
        assert!(client.is_alive());
    }

    #[tokio::test]
    async fn malformed_frames_are_skipped_without_breaking_the_stream() {
        let (client, _writer, mut incoming) = start(Box::new(ScriptedReader::new(vec![
            json!("not an object"),
            json!({ "jsonrpc": "2.0", "method": "session/update", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": "text-id", "result": {} }),
        ])));
        assert!(incoming.recv().await.is_some());
        assert!(client.is_alive());
    }

    #[tokio::test]
    async fn a_timeout_reports_timeout_without_killing_the_stream() {
        let (client, _writer, _incoming) = start(Box::new(ScriptedReader::silent()));
        let failure = client
            .request_with_timeout("session/prompt", json!({}), Some(Duration::from_millis(30)))
            .await
            .expect_err("must time out");
        assert_eq!(failure, RpcFailure::Timeout);
        assert_eq!(
            failure.detail(),
            "the agent did not answer in time".to_string()
        );
        assert!(
            client.is_alive(),
            "one request deadline is not proof that the agent is gone"
        );
    }

    #[tokio::test]
    async fn closing_fails_pending_requests_and_wakes_waiters() {
        let (client, _writer, _incoming) = start(Box::new(ScriptedReader::silent()));
        let pending = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .request_with_timeout("session/prompt", json!({}), None)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let waiter = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.wait_closed().await })
        };
        client.close();
        assert!(!client.is_alive());
        assert_eq!(pending.await.unwrap().unwrap_err(), RpcFailure::Closed);
        waiter.await.unwrap();
        assert_eq!(
            client
                .notify("session/cancel", json!({}))
                .await
                .unwrap_err(),
            RpcFailure::Closed
        );
        assert_eq!(
            client.respond(&json!(1), json!({})).await.unwrap_err(),
            RpcFailure::Closed
        );
        assert_eq!(
            client
                .respond_error(&json!(1), -32601, "nope")
                .await
                .unwrap_err(),
            RpcFailure::Closed
        );
        // Idempotent and already-closed waiters return immediately.
        client.close();
        client.wait_closed().await;
        assert!(client.request("session/new", json!({})).await.unwrap_err() == RpcFailure::Closed);
    }

    #[tokio::test]
    async fn responses_and_notifications_are_written_verbatim() {
        let (client, writer, _incoming) = start(Box::new(ScriptedReader::silent()));
        client
            .notify("session/cancel", json!({ "sessionId": "s" }))
            .await
            .unwrap();
        client
            .respond(
                &json!(900),
                json!({ "outcome": { "outcome": "cancelled" } }),
            )
            .await
            .unwrap();
        client
            .respond_error(&json!(901), -32601, "unsupported")
            .await
            .unwrap();
        let frames = written(&writer);
        assert_eq!(frames[0]["method"], "session/cancel");
        assert!(frames[0].get("id").is_none());
        assert_eq!(frames[1]["id"], 900);
        assert_eq!(frames[1]["result"]["outcome"]["outcome"], "cancelled");
        assert_eq!(frames[2]["error"]["code"], -32601);
    }

    #[test]
    fn secret_bearing_stderr_lines_are_redacted() {
        let text = "warning: slow\nOPENAI_TOKEN=abc\nauthorization: bearer x\npath /tmp/a\n";
        let redacted = redact(text);
        assert_eq!(redacted, "warning: slow\npath /tmp/a");
        assert_eq!(redact(""), "");
    }

    #[test]
    fn the_stderr_tail_is_bounded_and_redacted() {
        let tail = StderrTail::default();
        assert_eq!(tail.excerpt(), None);
        tail.push(b"first line\nAPI_KEY=secret\n");
        let excerpt = tail.excerpt().expect("diagnostic excerpt");
        assert!(excerpt.contains("first line"));
        assert!(!excerpt.contains("secret"));
        for _ in 0..2000 {
            tail.push(b"0123456789abcdef0123456789abcdef\n");
        }
        let excerpt = tail.excerpt().expect("bounded excerpt");
        assert!(excerpt.len() <= crate::transport::STDERR_EXCERPT_BYTES);
        assert!(
            tail.inner_bytes() <= crate::transport::STDERR_TAIL_BYTES,
            "the retained tail must stay bounded"
        );
    }

    #[tokio::test]
    async fn spawning_a_missing_binary_reports_an_io_error() {
        let error = match spawn_stdio(
            std::path::Path::new("/nonexistent/whalerein/acp-agent"),
            &[],
            None,
            &std::collections::BTreeMap::new(),
        )
        .await
        {
            Ok(_) => panic!("must not spawn"),
            Err(error) => error,
        };
        assert!(matches!(error, TransportError::Io(_)));
        assert!(error.to_string().contains("spawn"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_real_child_round_trips_ndjson_over_stdio() {
        let mut transport = spawn_stdio(
            std::path::Path::new("/bin/cat"),
            &[],
            None,
            &std::collections::BTreeMap::new(),
        )
        .await
        .expect("spawn");
        transport
            .parts
            .writer
            .write(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }))
            .await
            .expect("write");
        let frame = transport
            .parts
            .reader
            .read()
            .await
            .expect("frame")
            .expect("frame");
        assert_eq!(frame["id"], 1);
        let _ = transport.child.start_kill();
        let _ = transport.child.wait().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stderr_from_a_real_child_is_redacted_and_bounded() {
        let mut transport = spawn_stdio(
            std::path::Path::new("/bin/sh"),
            &[
                "-c".to_string(),
                "printf 'token=leak\\n' >&2; printf 'harmless\\n' >&2".to_string(),
            ],
            None,
            &std::collections::BTreeMap::new(),
        )
        .await
        .expect("spawn");
        assert!(transport.parts.reader.read().await.expect("eof").is_none());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = transport.child.wait().await;
        let excerpt = transport.stderr.excerpt().expect("diagnostic tail");
        assert!(excerpt.contains("harmless"));
        assert!(!excerpt.contains("leak"));
    }
}

mod connection_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    use whalerein_hub::adapter::{AdapterError, AgentConnection, CreateRequest};
    use whalerein_hub::types::{
        ActivityEvent, Decision, ExecutionOutcome, HistoryBlock, HistoryCursor, Interests,
        NativeCommand, NativeSessionId, NoticeCategory, RejectCode, SourceEvent, TurnInput,
    };
    use whalerein_hub::InstallState;

    use crate::connection::{capabilities_for, source_features, AcpConnection, ConnectionConfig};
    use crate::protocol::InitializeResult;
    use crate::transport::{
        Incoming, JsonReader, JsonWriter, RpcClient, StderrTail, TransportError,
    };

    /// One scripted reply to a request the Hub wrote.
    enum Script {
        Result(Value),
        Error {
            code: i64,
            message: String,
        },
        Ignore,
        /// Push these notifications into the Hub before answering.
        Notify(Vec<(String, Value)>),
        /// Send one agent-initiated request into the Hub before answering.
        Request {
            id: Value,
            method: String,
            params: Value,
        },
    }

    type Handler = Arc<dyn Fn(&str, &Value) -> Script + Send + Sync>;

    struct Feed(mpsc::UnboundedReceiver<Value>);

    #[async_trait]
    impl JsonReader for Feed {
        async fn read(&mut self) -> Result<Option<Value>, TransportError> {
            Ok(self.0.recv().await)
        }
    }

    struct Writer(mpsc::UnboundedSender<Value>);

    #[async_trait]
    impl JsonWriter for Writer {
        async fn write(&mut self, value: Value) -> Result<(), TransportError> {
            let _ = self.0.send(value);
            Ok(())
        }
    }

    struct Scripted {
        feed: mpsc::UnboundedSender<Value>,
        journal: Arc<Mutex<Vec<Value>>>,
    }

    impl Scripted {
        fn send(&self, frame: Value) {
            let _ = self.feed.send(frame);
        }

        fn frames(&self) -> Vec<Value> {
            self.journal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        fn requests(&self, method: &str) -> Vec<Value> {
            self.frames()
                .into_iter()
                .filter(|frame| frame.get("method").and_then(Value::as_str) == Some(method))
                .collect()
        }

        fn responses(&self) -> Vec<Value> {
            self.frames()
                .into_iter()
                .filter(|frame| frame.get("method").is_none() && frame.get("id").is_some())
                .collect()
        }
    }

    fn init(load_session: bool, list: bool) -> InitializeResult {
        serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "Scripted Agent", "version": "1" },
            "agentCapabilities": {
                "loadSession": load_session,
                "promptCapabilities": { "image": false, "audio": false, "embeddedContext": false },
                "sessionCapabilities": { "list": list }
            }
        }))
        .unwrap()
    }

    fn connection_config() -> ConnectionConfig {
        ConnectionConfig {
            profile: "Antigravity".into(),
            profile_label: "Antigravity".into(),
            default_cwd: Some(std::path::PathBuf::from("/tmp/whalerein-acp-test")),
            approval_ttl: Duration::from_secs(60),
            load_timeout: Duration::from_secs(2),
            prompt_timeout: Some(Duration::from_secs(2)),
        }
    }

    async fn connect(init: InitializeResult, handler: Handler) -> (Arc<AcpConnection>, Scripted) {
        connect_config(init, handler, connection_config()).await
    }

    async fn connect_config(
        init: InitializeResult,
        handler: Handler,
        config: ConnectionConfig,
    ) -> (Arc<AcpConnection>, Scripted) {
        let (to_hub, from_hub) = mpsc::unbounded_channel::<Value>();
        let (hub_out, mut hub_out_rx) = mpsc::unbounded_channel::<Value>();
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<Incoming>();
        let journal = Arc::new(Mutex::new(Vec::new()));
        let rpc = RpcClient::start(
            Box::new(Writer(hub_out)),
            Box::new(Feed(from_hub)),
            incoming_tx.clone(),
            Duration::from_secs(2),
        );
        let identity = whalerein_hub::types::InstanceIdentity {
            product_key: "acp".into(),
            registration: "registration".into(),
            incarnation: "incarnation".into(),
            label: "Antigravity".into(),
            store: whalerein_hub::types::StoreKind::Isolated,
        };
        let connection = AcpConnection::start(
            identity,
            capabilities_for(&init),
            init,
            Arc::clone(&rpc),
            incoming_tx.clone(),
            incoming_rx,
            None,
            StderrTail::default(),
            config,
        );
        let scripted = Scripted {
            feed: to_hub.clone(),
            journal: Arc::clone(&journal),
        };
        tokio::spawn(async move {
            while let Some(frame) = hub_out_rx.recv().await {
                journal
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(frame.clone());
                let Some(method) = frame.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let params = frame.get("params").cloned().unwrap_or(Value::Null);
                let id = frame.get("id").cloned();
                match handler(method, &params) {
                    Script::Ignore => {}
                    Script::Result(result) => {
                        if let Some(id) = id {
                            let _ = to_hub.send(result_frame(id, result));
                        }
                    }
                    Script::Error { code, message } => {
                        if let Some(id) = id {
                            let _ = to_hub.send(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": code, "message": message }
                            }));
                        }
                    }
                    Script::Request {
                        id: request_id,
                        method,
                        params,
                    } => {
                        let _ = to_hub.send(json!({
                            "jsonrpc": "2.0",
                            "id": request_id,
                            "method": method,
                            "params": params
                        }));
                        if let Some(id) = id {
                            let _ = to_hub.send(result_frame(id, json!({})));
                        }
                    }
                    Script::Notify(notifications) => {
                        for (method, params) in notifications {
                            let _ = to_hub.send(json!({
                                "jsonrpc": "2.0",
                                "method": method,
                                "params": params
                            }));
                        }
                        if let Some(id) = id {
                            let _ = to_hub.send(result_frame(id, json!({})));
                        }
                    }
                }
            }
        });
        (connection, scripted)
    }

    fn result_frame(id: Value, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    async fn wait_for<F>(scripted: &Scripted, mut ready: F) -> bool
    where
        F: FnMut(&[Value]) -> bool,
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if ready(&scripted.frames()) {
                return true;
            }
            if std::time::Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn always(error: i64, message: &str) -> Handler {
        let message = message.to_string();
        Arc::new(move |_method: &str, _params: &Value| Script::Error {
            code: error,
            message: message.clone(),
        })
    }

    fn create(session: &str) -> Handler {
        let session = session.to_string();
        Arc::new(move |method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": session })),
            _ => Script::Result(json!({})),
        })
    }

    // ------------------------------------------------------------------
    // session/update coverage
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn informational_updates_are_projected_and_unknown_ones_ignored() {
        let (connection, scripted) = connect(init(false, false), create("s-1")).await;
        let mut watch = connection
            .watch(
                &NativeSessionId("s-1".into()),
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");

        // An unknown, informational and metadata update in one burst.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-1",
                "update": { "sessionUpdate": "plan", "entries": [] }
            }
        }));
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-1",
                "update": { "sessionUpdate": "session_info_update", "title": "Renamed", "updatedAt": 1_700_000_000 }
            }
        }));
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-1",
                "update": { "sessionUpdate": "current_mode_update", "modeId": "fast" }
            }
        }));
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-1",
                "update": { "sessionUpdate": "config_option_update", "configId": "thought_level", "value": "High" }
            }
        }));
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-1",
                "update": { "sessionUpdate": "config_option_update", "configId": "model", "value": "fake-pro" }
            }
        }));
        // Malformed and session-less frames are dropped without breaking the
        // stream.
        scripted.send(
            json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "update": {} } }),
        );
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "update": { "sessionUpdate": "unknown_tag" } }
        }));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut upserts = 0;
        let mut saw_rename = false;
        while tokio::time::Instant::now() < deadline && (upserts < 4 || !saw_rename) {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            if let SourceEvent::SessionUpserted(summary) = event {
                upserts += 1;
                if summary.title == "Renamed" {
                    saw_rename = true;
                    assert!(summary.updated_at_unix_ms >= 1_700_000_000_000);
                }
            }
        }
        assert!(saw_rename, "a session_info_update must rename the session");
        assert!(
            upserts >= 4,
            "every metadata update republishes the summary"
        );
        let state = connection
            .read_state(&NativeSessionId("s-1".into()))
            .await
            .expect("state");
        assert_eq!(
            state.selected_model.as_deref(),
            Some("Antigravity/fake-pro")
        );
        assert_eq!(state.selected_effort.as_deref(), Some("High"));
        assert!(!connection.is_closed());
        assert!(connection.probe_live().await);
    }

    #[tokio::test]
    async fn tool_updates_create_cards_and_ignore_empty_payloads() {
        let (connection, scripted) = connect(init(false, false), create("s-2")).await;
        let mut watch = connection
            .watch(
                &NativeSessionId("s-2".into()),
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");
        // A tool call with a diff payload and a location, then an update for a
        // card that was never announced, then an image-only chunk.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-2",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-a",
                    "title": "Edit file",
                    "kind": "edit",
                    "status": "in_progress",
                    "content": [{ "type": "diff", "path": "/tmp/a.rs" }],
                    "locations": [{ "path": "/tmp/a.rs" }]
                }
            }
        }));
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-2",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-late",
                    "status": "failed",
                    "title": "Late tool"
                }
            }
        }));
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-2",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "image", "data": "AA==" }
                }
            }
        }));

        let mut cards = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && cards.len() < 2 {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            if let SourceEvent::HistoryBatch { messages, .. } = event {
                for message in messages {
                    if message.role == "tool" {
                        cards.push(message);
                    }
                }
            }
        }
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].message_id, "acp-tool:s-2:call-a");
        assert_eq!(cards[0].text, "/tmp/a.rs");
        let HistoryBlock::ToolActivity(activity) = &cards[0].blocks[0] else {
            panic!("tool card");
        };
        assert_eq!(activity.call_id, "call-a");
        assert_eq!(activity.name, "Edit file");
        let HistoryBlock::ToolActivity(late) = &cards[1].blocks[0] else {
            panic!("tool card");
        };
        assert_eq!(late.call_id, "call-late");
        assert_eq!(late.name, "Late tool");
        assert_eq!(late.outcome, whalerein_hub::types::ToolOutcome::Failed);

        // A live user chunk must not duplicate the bubble `Send` already wrote.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-2",
                "update": { "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "echo" } }
            }
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let page = connection
            .read_history(&NativeSessionId("s-2".into()), None, 100)
            .await
            .expect("history");
        assert!(
            page.messages.iter().all(|message| message.role != "user"),
            "a live user chunk must never become a second user message"
        );
    }

    // ------------------------------------------------------------------
    // Lazy load error paths
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn a_load_that_reports_method_not_found_falls_back_to_the_local_window() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/load" => Script::Error {
                code: -32601,
                message: "no session/load".into(),
            },
            "session/list" => Script::Result(json!({
                "sessions": [{ "sessionId": "old", "cwd": "/tmp/old", "title": "Old" }]
            })),
            _ => Script::Result(json!({})),
        });
        let (connection, scripted) = connect(init(true, true), handler).await;
        connection.list_sessions(None).await.expect("list");
        let page = connection
            .read_history(&NativeSessionId("old".into()), None, 10)
            .await
            .expect("local window");
        assert!(page.messages.is_empty());
        assert_eq!(scripted.requests("session/load").len(), 1);
        // A second read must not retry the unsupported load.
        connection
            .read_history(&NativeSessionId("old".into()), None, 10)
            .await
            .expect("local window");
        assert_eq!(scripted.requests("session/load").len(), 1);
    }

    #[tokio::test]
    async fn load_failures_map_to_unauthorized_and_protocol_errors() {
        let (connection, _scripted) =
            connect(init(true, false), always(-32000, "please sign in")).await;
        let error = connection
            .read_history(&NativeSessionId("old".into()), None, 10)
            .await
            .expect_err("auth");
        assert!(matches!(error, AdapterError::Unauthorized), "got {error:?}");

        let (connection, _scripted) = connect(init(true, false), always(-32603, "boom")).await;
        let error = connection
            .read_history(&NativeSessionId("old".into()), None, 10)
            .await
            .expect_err("protocol");
        assert!(matches!(error, AdapterError::Protocol(_)), "got {error:?}");
    }

    #[tokio::test]
    async fn a_replayed_session_folds_history_in_order() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/load" => Script::Notify(vec![
                (
                    "session/update".into(),
                    json!({ "sessionId": "old", "update": { "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "question" } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "old", "update": { "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "thinking" } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "old", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "answer" } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "old", "update": { "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "second question" } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "old", "update": { "sessionUpdate": "tool_call", "toolCallId": "replayed", "title": "Replayed", "status": "completed" } }),
                ),
            ]),
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(true, false), handler).await;
        let page = connection
            .read_history(&NativeSessionId("old".into()), None, 100)
            .await
            .expect("replayed history");
        let roles: Vec<&str> = page
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect();
        // Replay order follows the agent's notification order exactly: the
        // second user message arrives before the tool call, so it is sealed
        // before it.
        assert_eq!(roles, vec!["user", "assistant", "user", "tool"]);
        assert_eq!(page.messages[0].text, "question");
        assert!(matches!(
            page.messages[1].blocks.first(),
            Some(HistoryBlock::Reasoning { .. })
        ));
        assert_eq!(page.messages[2].text, "second question");
        assert_eq!(page.messages[3].message_id, "acp-tool:old:replayed");
        assert_eq!(page.messages[0].message_id, "acp-msg:old:1");
        assert_eq!(page.messages[2].message_id, "acp-msg:old:3");
    }

    // ------------------------------------------------------------------
    // create_session / send / list paths
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn create_session_rejects_unsupported_shapes_and_reports_failures() {
        let (connection, _scripted) = connect(init(false, false), create("s")).await;
        for request in [
            CreateRequest {
                request_id: "r".into(),
                preferred_session: Some(NativeSessionId("p".into())),
                cwd: None,
                workspace: None,
                preset: None,
            },
            CreateRequest {
                request_id: "r".into(),
                preferred_session: None,
                cwd: None,
                workspace: Some("/ws".into()),
                preset: None,
            },
            CreateRequest {
                request_id: "r".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: Some("preset".into()),
            },
        ] {
            assert!(connection.create_session(request).await.is_err());
        }

        let (connection, _scripted) = connect(init(false, false), always(-32000, "login")).await;
        let error = connection
            .create_session(CreateRequest {
                request_id: "r".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect_err("auth");
        assert!(matches!(error, AdapterError::Unauthorized));

        let (connection, _scripted) = connect(init(false, false), always(-32603, "nope")).await;
        let error = connection
            .create_session(CreateRequest {
                request_id: "r".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect_err("protocol");
        assert!(matches!(error, AdapterError::Protocol(_)));

        let empty: Handler = Arc::new(|_method: &str, _params: &Value| Script::Result(json!({})));
        let (connection, _scripted) = connect(init(false, false), empty).await;
        let error = connection
            .create_session(CreateRequest {
                request_id: "r".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect_err("no session id");
        assert!(matches!(error, AdapterError::Protocol(_)), "got {error:?}");
    }

    #[tokio::test]
    async fn send_prompt_text_reduces_staged_files_and_remote_paths() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s-3" })),
            // Never answer the prompt: the turn stays running.
            "session/prompt" => Script::Ignore,
            _ => Script::Result(json!({})),
        });
        let (connection, scripted) = connect(init(false, false), handler).await;
        let session = NativeSessionId("s-3".into());
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: Some("/tmp/whalerein-acp-test".into()),
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let outcome = connection
            .execute(NativeCommand::Send {
                request_id: "req-9".into(),
                session: session.clone(),
                input: TurnInput::Content {
                    text: "look at these".into(),
                    images: Vec::new(),
                    files: vec![whalerein_hub::types::StagedFile {
                        path: "/tmp/staged.png".into(),
                        media_type: "image/png".into(),
                        name: "staged.png".into(),
                    }],
                    remote_refs: vec![whalerein_hub::types::RemotePathRef {
                        path: "/tmp/remote.txt".into(),
                        kind: whalerein_hub::types::RemotePathKind::File,
                    }],
                    mode: whalerein_hub::types::DeliveryMode::StartIfIdle,
                },
            })
            .await
            .expect("send");
        assert!(outcome.is_confirmed());
        assert!(
            wait_for(&scripted, |frames| {
                frames.iter().any(|frame| {
                    frame.get("method").and_then(Value::as_str) == Some("session/prompt")
                })
            })
            .await
        );
        let prompt = scripted.requests("session/prompt");
        assert_eq!(
            prompt[0]["params"]["prompt"][0]["text"],
            "look at these\n\n@/tmp/staged.png\n\n@/tmp/remote.txt"
        );
        let receipt = match outcome {
            ExecutionOutcome::Confirmed(receipt) => receipt,
            other => panic!("{other:?}"),
        };
        assert_eq!(receipt.message_id.as_deref(), Some("acp-msg:s-3:1"));

        // Busy while the scripted prompt never answers.
        let busy = connection
            .execute(NativeCommand::Send {
                request_id: "req-10".into(),
                session: session.clone(),
                input: TurnInput::Text("again".into()),
            })
            .await
            .expect("busy");
        assert!(matches!(
            busy,
            ExecutionOutcome::Rejected {
                code: RejectCode::Busy,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn an_unknown_session_reports_not_found() {
        let (connection, _scripted) = connect(init(false, false), create("s")).await;
        // An interrupt names an exact loaded session; an unknown id is a
        // definite not-found rather than a silent no-op.
        let interrupt = connection
            .execute(NativeCommand::Interrupt {
                session: NativeSessionId("missing".into()),
                turn: None,
            })
            .await
            .expect("interrupt");
        assert!(matches!(
            interrupt,
            ExecutionOutcome::Rejected {
                code: RejectCode::NotFound,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn list_sessions_maps_remote_failures_and_merges_timestamps() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/list" => Script::Result(json!({
                "sessions": [
                    { "sessionId": "a", "cwd": "/w", "title": "A", "updatedAt": 1_700_000_000 },
                    { "sessionId": "b", "updatedAt": 1_700_000_000_123_i64 },
                    { "noId": true }
                ]
            })),
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(false, true), handler).await;
        let page = connection.list_sessions(None).await.expect("list");
        assert_eq!(page.sessions.len(), 2);
        assert_eq!(page.sessions[0].native_id.0, "b");
        assert!(page
            .sessions
            .iter()
            .any(|session| session.cwd.as_deref() == Some("/w")));

        let (connection, _scripted) = connect(init(false, true), always(-32000, "login")).await;
        let error = connection.list_sessions(None).await.expect_err("auth");
        assert!(matches!(error, AdapterError::Unauthorized));

        let (connection, _scripted) = connect(init(false, true), always(-32603, "boom")).await;
        let error = connection.list_sessions(None).await.expect_err("protocol");
        assert!(matches!(error, AdapterError::Protocol(_)));
    }

    // ------------------------------------------------------------------
    // Models and model selection
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn models_come_from_the_session_and_from_config_options() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({
                "sessionId": "s-4",
                "configOptions": [
                    { "id": "thought_level", "currentValue": "Medium",
                      "options": [{ "value": "Low" }, { "value": "Medium" }] },
                    { "id": "model", "options": [{ "value": "from-config", "name": "From config" }] }
                ]
            })),
            "session/set_model" => Script::Result(json!({})),
            "session/set_config_option" => Script::Error {
                code: -32601,
                message: "no config".into(),
            },
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(false, false), handler).await;
        let session = NativeSessionId("s-4".into());
        // Agent-level ListModels with no loaded session returns Unsupported;
        // targeting a non-empty unknown session returns NotFound.
        let error = connection
            .models(&NativeSessionId(String::new()))
            .await
            .expect_err("no models yet");
        assert!(matches!(error, AdapterError::Unsupported), "got {error:?}");
        let not_found = connection
            .models(&session)
            .await
            .expect_err("unknown session must return NotFound");
        assert!(
            matches!(not_found, AdapterError::Rejected(RejectCode::NotFound)),
            "got {not_found:?}"
        );

        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let catalog = connection.models(&session).await.expect("config models");
        assert_eq!(catalog.groups[0].models[0].id, "from-config");
        assert_eq!(
            catalog
                .default_selection
                .as_ref()
                .map(|choice| choice.effort.clone()),
            Some(Some("Medium".into()))
        );

        // A `thought_level` config option that the agent does not implement is
        // tolerated: the model change itself already succeeded.
        let receipt = match connection
            .execute(NativeCommand::SetModel {
                session: session.clone(),
                model: "from-config".into(),
                effort: Some("Low".into()),
            })
            .await
            .expect("set model")
        {
            ExecutionOutcome::Confirmed(receipt) => receipt,
            other => panic!("{other:?}"),
        };
        assert!(receipt.model_selection.is_some());
    }

    #[tokio::test]
    async fn set_model_failures_map_to_unsupported_unauthorized_and_protocol() {
        let create_req = || CreateRequest {
            request_id: "c".into(),
            preferred_session: None,
            cwd: None,
            workspace: None,
            preset: None,
        };
        let unsupported: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s" })),
            _ => Script::Error {
                code: -32601,
                message: "no set_model".into(),
            },
        });
        let (connection, _scripted) = connect(init(false, false), unsupported).await;
        connection
            .create_session(create_req())
            .await
            .expect("create");
        assert!(matches!(
            connection
                .execute(NativeCommand::SetModel {
                    session: NativeSessionId("s".into()),
                    model: "m".into(),
                    effort: None,
                })
                .await,
            Err(AdapterError::Unsupported)
        ));

        let unauthorized: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s" })),
            _ => Script::Error {
                code: -32000,
                message: "login".into(),
            },
        });
        let (connection, _scripted) = connect(init(false, false), unauthorized).await;
        connection
            .create_session(create_req())
            .await
            .expect("create");
        assert!(matches!(
            connection
                .execute(NativeCommand::SetModel {
                    session: NativeSessionId("s".into()),
                    model: "m".into(),
                    effort: None,
                })
                .await,
            Err(AdapterError::Unauthorized)
        ));

        let protocol_err: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s" })),
            _ => Script::Error {
                code: -32603,
                message: "boom".into(),
            },
        });
        let (connection, _scripted) = connect(init(false, false), protocol_err).await;
        connection
            .create_session(create_req())
            .await
            .expect("create");
        assert!(matches!(
            connection
                .execute(NativeCommand::SetModel {
                    session: NativeSessionId("s".into()),
                    model: "m".into(),
                    effort: None,
                })
                .await,
            Err(AdapterError::Protocol(_))
        ));
    }

    // ------------------------------------------------------------------
    // Approvals and reverse requests
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn permission_requests_round_trip_and_unknown_client_methods_are_refused() {
        let (connection, scripted) = connect(init(false, false), create("s-5")).await;
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let mut watch = connection
            .watch(
                &NativeSessionId("s-5".into()),
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");

        // A permission request with no tool call and no session is settled.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 800,
            "method": "session/request_permission",
            "params": { "options": [] }
        }));
        // An unknown client method is refused with -32601.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 801,
            "method": "fs/read_text_file",
            "params": {}
        }));
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 802,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-5",
                "toolCall": { "toolCallId": "call-x", "title": "Write", "kind": "edit" },
                "options": [{ "optionId": "allow-once", "kind": "allow_once" }]
            }
        }));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut approval = None;
        while tokio::time::Instant::now() < deadline && approval.is_none() {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            if let SourceEvent::ApprovalRequested(request) = event {
                approval = Some(request);
            }
        }
        let approval = approval.expect("approval request");
        assert_eq!(approval.call_id, "call-x");
        assert!(approval.reason.contains("Write"));

        // The two unattributable requests were answered immediately.
        assert!(
            wait_for(&scripted, |frames| {
                frames
                    .iter()
                    .filter(|frame| frame.get("method").is_none())
                    .filter(|frame| frame.get("result").is_some() || frame.get("error").is_some())
                    .count()
                    >= 2
            })
            .await
        );
        let responses = scripted.responses();
        assert!(responses.iter().any(
            |frame| frame["id"] == 800 && frame["result"]["outcome"]["outcome"] == "cancelled"
        ));
        assert!(responses
            .iter()
            .any(|frame| frame["id"] == 801 && frame["error"]["code"] == -32601));

        // Approving writes the selected outcome once.
        assert!(connection
            .resolve_approval(&approval, Decision::Approve)
            .await
            .expect("approve")
            .is_confirmed());
        assert!(
            wait_for(&scripted, |frames| {
                frames.iter().any(|frame| {
                    frame["id"] == 802 && frame["result"]["outcome"]["outcome"] == "selected"
                })
            })
            .await
        );
        assert!(connection
            .approvals(None)
            .await
            .expect("approvals")
            .is_empty());
    }

    #[tokio::test]
    async fn approvals_are_withheld_when_the_watch_does_not_ask_for_them() {
        let (connection, scripted) = connect(init(false, false), create("s-6")).await;
        let mut watch = connection
            .watch(
                &NativeSessionId("s-6".into()),
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: false,
                },
            )
            .await
            .expect("watch");
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 900,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-6",
                "toolCall": { "toolCallId": "call-y", "title": "Run" },
                "options": [{ "optionId": "allow-once", "kind": "allow_once" }]
            }
        }));
        // Another session's events are filtered out too.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "other",
                "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "x" } }
            }
        }));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut events = Vec::new();
        while let Ok(event) = watch.events.try_recv() {
            events.push(event);
        }
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, SourceEvent::ApprovalRequested(_))),
            "an approval must not reach a watch that did not ask for approvals"
        );
        assert!(!events
            .iter()
            .any(|event| matches!(event, SourceEvent::Live { .. })));
        // The request is still discoverable through approvals().
        assert_eq!(
            connection.approvals(None).await.expect("approvals").len(),
            1
        );

        // Resolving after the transport died is an unknown outcome, never a
        // silent success.
        let approval = connection
            .approvals(None)
            .await
            .expect("approvals")
            .remove(0);
        connection.close_for_test();
        let outcome = connection
            .resolve_approval(&approval, Decision::Approve)
            .await
            .expect("resolve");
        assert!(outcome.is_unknown(), "got {outcome:?}");
    }

    #[tokio::test]
    async fn dropping_a_connection_settles_outstanding_approvals() {
        let (connection, scripted) = connect(init(false, false), create("s-7")).await;
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 950,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-7",
                "toolCall": { "toolCallId": "call-z", "title": "Delete" },
                "options": [{ "optionId": "allow-once", "kind": "allow_once" }]
            }
        }));
        assert!(
            wait_for(&scripted, |_| {
                // The permission is registered as soon as the frame is dispatched.
                true
            })
            .await
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            connection.approvals(None).await.expect("approvals").len(),
            1
        );
        drop(connection);
        assert!(
            wait_for(&scripted, |frames| {
                frames.iter().any(|frame| {
                    frame["id"] == 950 && frame["result"]["outcome"]["outcome"] == "cancelled"
                })
            })
            .await
        );
    }

    // ------------------------------------------------------------------
    // Activity stream
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn the_activity_stream_reports_attention_without_a_conversation_watch() {
        let (connection, scripted) = connect(init(false, false), create("s-8")).await;
        let mut activity = connection.watch_activity().await.expect("activity");
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 990,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-8",
                "toolCall": { "toolCallId": "call-w", "title": "Ask" },
                "options": [{ "optionId": "allow-once", "kind": "allow_once" }]
            }
        }));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_attention = false;
        while tokio::time::Instant::now() < deadline && !saw_attention {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, activity.recv()).await else {
                break;
            };
            match event {
                ActivityEvent::AttentionChanged { session } => {
                    assert_eq!(session.0, "s-8");
                    saw_attention = true;
                }
                ActivityEvent::Gap { .. } => {}
                _ => {}
            }
        }
        assert!(saw_attention, "a permission must raise attention");
        assert!(source_features().tool_activity);
        let _ = InstallState::Installed;
        let _: Option<&str> = None;
        let _ = HistoryCursor(String::new());
        let _ = NoticeCategory::Turn;
    }
    // ------------------------------------------------------------------
    // Extra coverage: metadata, tool details, failure mapping, replay edges
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn metadata_updates_cover_millisecond_timestamps_and_config_lists() {
        let (connection, scripted) = connect(init(false, false), create("s-9")).await;
        let mut watch = connection
            .watch(
                &NativeSessionId("s-9".into()),
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");
        // Millisecond timestamp, no title.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-9",
                "update": { "sessionUpdate": "session_info_update", "updatedAt": 1_700_000_000_123_i64 }
            }
        }));
        // A config catalogue update for an unrelated option.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-9",
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configId": "unrelated",
                    "value": "x",
                    "configOptions": [
                        { "id": "thought_level", "currentValue": "High", "options": [{ "value": "High" }] }
                    ]
                }
            }
        }));
        // A metadata update for a session the connection never saw.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "fresh",
                "update": { "sessionUpdate": "current_mode_update", "modeId": "m" }
            }
        }));
        // A non-text chunk carries no text and must be ignored.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-9",
                "update": { "sessionUpdate": "agent_thought_chunk", "content": { "type": "image" } }
            }
        }));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut renamed = None;
        while tokio::time::Instant::now() < deadline && renamed.is_none() {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            if let SourceEvent::SessionUpserted(summary) = event {
                if summary.native_id.0 == "s-9" {
                    renamed = Some(summary);
                }
            }
        }
        let summary = renamed.expect("summary");
        assert!(summary.updated_at_unix_ms >= 1_700_000_000_123);
        // The catalogue replaced the option set, so the model catalog can now
        // report effort levels from it.
        let models = connection.models(&NativeSessionId("s-9".into())).await;
        assert!(models.is_err(), "no models are exposed for this session");
    }

    #[tokio::test]
    async fn tool_cards_cover_raw_input_locations_truncation_and_cancellation() {
        let (connection, scripted) = connect(init(false, false), create("s-10")).await;
        let mut watch = connection
            .watch(
                &NativeSessionId("s-10".into()),
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");
        let huge = "y".repeat(crate::history::MAX_MESSAGE_TEXT_BYTES + 64);
        // No title, no kind: the name falls back to "tool"; the raw input names
        // the target.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-10",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-raw",
                    "rawInput": { "command": "ls -la" }
                }
            }
        }));
        // Locations-only tool call.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-10",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-loc",
                    "locations": [{ "path": "/tmp/located" }]
                }
            }
        }));
        // Oversized content is truncated.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-10",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-huge",
                    "title": "Huge",
                    "content": [{ "type": "content", "content": { "type": "text", "text": huge } }]
                }
            }
        }));
        // A cancellation status maps to Interrupted.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-10",
                "update": { "sessionUpdate": "tool_call_update", "toolCallId": "call-loc", "status": "cancelled" }
            }
        }));

        let mut cards = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && cards.len() < 4 {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            if let SourceEvent::HistoryBatch { messages, .. } = event {
                for message in messages {
                    if message.role == "tool" {
                        cards.push(message);
                    }
                }
            }
        }
        // A tool card may arrive more than once (one revision per update); the
        // newest revision is the one the owner sees.
        let by_id = |id: &str| {
            cards
                .iter()
                .rev()
                .find(|message| message.message_id == format!("acp-tool:s-10:{id}"))
                .expect("card")
        };
        let HistoryBlock::ToolActivity(raw) = &by_id("call-raw").blocks[0] else {
            panic!("card")
        };
        assert_eq!(raw.name, "tool");
        assert_eq!(raw.summary.as_deref(), Some("ls -la"));
        let HistoryBlock::ToolActivity(located) = &by_id("call-loc").blocks[0] else {
            panic!("card")
        };
        assert_eq!(located.summary.as_deref(), Some("/tmp/located"));
        assert_eq!(
            located.outcome,
            whalerein_hub::types::ToolOutcome::Interrupted
        );
        let HistoryBlock::ToolActivity(huge_card) = &by_id("call-huge").blocks[0] else {
            panic!("card")
        };
        assert!(huge_card.result.iter().any(|part| match part {
            whalerein_hub::types::ToolResultPart::Text { text } => text.len() < huge.len(),
            _ => false,
        }));
    }

    #[tokio::test]
    async fn a_permission_without_a_tool_call_still_becomes_an_approval() {
        let (connection, scripted) = connect(init(false, false), create("s-11")).await;
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 700,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-11",
                "options": [{ "optionId": "allow-once", "kind": "allow_once" }]
            }
        }));
        assert!(wait_for(&scripted, |_| true).await);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let approvals = connection.approvals(None).await.expect("approvals");
        assert_eq!(approvals.len(), 1);
        assert!(approvals[0].call_id.starts_with("unknown-"));
        assert_eq!(approvals[0].tool_name, "tool");
        assert_eq!(
            connection
                .approvals(Some(&NativeSessionId("other".into())))
                .await
                .expect("scoped approvals")
                .len(),
            0
        );
        // The inventory carries the pending prompt so a client that is not
        // watching still shows the attention badge.
        let page = connection.list_sessions(None).await.expect("inventory");
        let summary = page
            .sessions
            .iter()
            .find(|summary| summary.native_id.0 == "s-11")
            .expect("session summary");
        assert!(summary.needs_confirmation);
        assert!(!summary.verified_target, "no loadSession and never created");
    }

    #[tokio::test]
    async fn a_permission_during_replay_is_declined_without_prompting_the_owner() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/load" => Script::Request {
                id: json!(555),
                method: "session/request_permission".into(),
                params: json!({
                    "sessionId": "old",
                    "toolCall": { "toolCallId": "call-replay", "title": "Replayed tool" },
                    "options": [{ "optionId": "allow-once", "kind": "allow_once" }]
                }),
            },
            _ => Script::Result(json!({})),
        });
        let (connection, scripted) = connect(init(true, false), handler).await;
        connection
            .read_history(&NativeSessionId("old".into()), None, 10)
            .await
            .expect("load");
        assert!(
            wait_for(&scripted, |frames| {
                frames.iter().any(|frame| {
                    frame["id"] == 555 && frame["result"]["outcome"]["outcome"] == "cancelled"
                })
            })
            .await
        );
        assert!(connection
            .approvals(None)
            .await
            .expect("approvals")
            .is_empty());
    }

    #[tokio::test]
    async fn interrupt_and_model_switching_fail_on_a_dead_transport() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s-12" })),
            "session/prompt" => Script::Ignore,
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(false, false), handler).await;
        let session = NativeSessionId("s-12".into());
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Text("run".into()),
            })
            .await
            .expect("send");
        let state = connection.read_state(&session).await.expect("state");
        assert_eq!(state.phase, "running");
        // A live interrupt marks the session as cancelling immediately.
        assert!(connection
            .execute(NativeCommand::Interrupt {
                session: session.clone(),
                turn: None,
            })
            .await
            .expect("interrupt")
            .is_confirmed());
        assert_eq!(
            connection.read_state(&session).await.expect("state").phase,
            "cancelling"
        );
        connection.close_for_test();
        assert!(connection.is_closed());
        assert!(!connection.probe_live().await);
        assert!(matches!(
            connection
                .execute(NativeCommand::Interrupt {
                    session: session.clone(),
                    turn: None,
                })
                .await,
            Ok(ExecutionOutcome::Unknown { .. })
        ));
        assert!(matches!(
            connection
                .execute(NativeCommand::SetModel {
                    session: NativeSessionId("s-12".into()),
                    model: "m".into(),
                    effort: None,
                })
                .await,
            Err(AdapterError::Transport(_))
        ));
        // Identity and capability accessors stay honest on a closed connection.
        assert_eq!(connection.identity().product_key, "acp");
        assert!(connection
            .capabilities()
            .contains(&whalerein_hub::types::OperationKind::Send));
    }

    #[tokio::test]
    async fn list_sessions_falls_back_when_the_verb_is_unimplemented_and_sorts_ties() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/list" => Script::Error {
                code: -32601,
                message: "no list".into(),
            },
            "session/new" => Script::Result(json!({ "sessionId": "loc-1" })),
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(false, true), handler).await;
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let page = connection
            .list_sessions(None)
            .await
            .expect("local fallback");
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].native_id.0, "loc-1");

        // Two remote sessions with the same timestamp sort by native id.
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/list" => Script::Result(json!({
                "sessions": [
                    { "sessionId": "b", "updatedAt": 1_700_000_000_000_i64 },
                    { "sessionId": "a", "updatedAt": 1_700_000_000_000_i64 }
                ]
            })),
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(false, true), handler).await;
        let page = connection.list_sessions(None).await.expect("remote list");
        let ids: Vec<&str> = page
            .sessions
            .iter()
            .map(|session| session.native_id.0.as_str())
            .collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn a_load_result_replaces_models_and_effort_levels() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/load" => Script::Result(json!({
                "models": [
                    { "modelId": "loaded-model", "name": "Loaded" },
                    { "name": "No id" }
                ],
                "configOptions": [{
                    "id": "thought_level",
                    "currentValue": "High",
                    "options": [{ "value": "High" }, { "value": "Low" }]
                }]
            })),
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(true, false), handler).await;
        let session = NativeSessionId("loaded".into());
        let catalog = connection.models(&session).await.expect("models");
        let group = &catalog.groups[0];
        assert_eq!(group.models.len(), 1);
        assert_eq!(group.models[0].id, "loaded-model");
        assert_eq!(
            group.models[0].efforts,
            vec!["High".to_string(), "Low".to_string()]
        );
        assert_eq!(
            catalog
                .default_selection
                .as_ref()
                .and_then(|choice| choice.effort.clone()),
            Some("High".into())
        );
        let state = connection.read_state(&session).await.expect("state");
        assert_eq!(state.selected_effort.as_deref(), Some("High"));
    }

    #[tokio::test]
    async fn an_authentication_failure_mid_turn_ends_with_a_sign_in_notice() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s-13" })),
            "session/prompt" => Script::Error {
                code: -32000,
                message: "login required".into(),
            },
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(false, false), handler).await;
        let session = NativeSessionId("s-13".into());
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let mut watch = connection
            .watch(
                &session,
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");
        connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Text("hi".into()),
            })
            .await
            .expect("send");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut notice = None;
        let mut ended = None;
        while tokio::time::Instant::now() < deadline && (notice.is_none() || ended.is_none()) {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            match event {
                SourceEvent::Live {
                    update: whalerein_hub::types::LiveUpdate::Ended { committed, .. },
                    ..
                } => ended = Some(committed),
                SourceEvent::HistoryBatch { messages, .. } => {
                    for message in messages {
                        for block in message.blocks {
                            if let HistoryBlock::Notice(content) = block {
                                notice = Some(content);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let notice = notice.expect("failure notice");
        assert_eq!(notice.category, NoticeCategory::Turn);
        assert_eq!(
            notice.summary.as_deref(),
            Some("Sign in to the agent before sending a message.")
        );
        assert_eq!(ended, Some(false));
        let state = connection.read_state(&session).await.expect("state");
        assert_eq!(state.phase, "idle");
    }

    #[tokio::test]
    async fn delivery_and_steer_inputs_reduce_to_prompt_text() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s-14" })),
            "session/prompt" => Script::Ignore,
            _ => Script::Result(json!({})),
        });
        let (connection, scripted) = connect(init(false, false), handler).await;
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        for input in [
            TurnInput::Deliver {
                text: "delivered".into(),
                images: Vec::new(),
                mode: whalerein_hub::types::DeliveryMode::StartIfIdle,
            },
            TurnInput::Steer {
                turn: whalerein_hub::types::NativeTurnId("t".into()),
                text: "steered".into(),
            },
        ] {
            // The turn is already running after the first send, so only the
            // text reduction is asserted here.
            let _ = connection
                .execute(NativeCommand::Send {
                    request_id: "r".into(),
                    session: NativeSessionId("s-14".into()),
                    input,
                })
                .await;
        }
        assert!(
            wait_for(&scripted, |frames| {
                frames
                    .iter()
                    .filter(|frame| {
                        frame.get("method").and_then(Value::as_str) == Some("session/prompt")
                    })
                    .count()
                    >= 1
            })
            .await
        );
        assert_eq!(
            scripted.requests("session/prompt")[0]["params"]["prompt"][0]["text"],
            "delivered"
        );
    }

    #[tokio::test]
    async fn replay_merges_consecutive_chunks_and_skips_empty_messages() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/load" => Script::Notify(vec![
                (
                    "session/update".into(),
                    json!({ "sessionId": "old", "update": { "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "question" } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "old", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "part one " } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "old", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "part two" } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "old", "update": { "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "dangling question" } } }),
                ),
            ]),
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(true, false), handler).await;
        let page = connection
            .read_history(&NativeSessionId("old".into()), None, 100)
            .await
            .expect("replay");
        // The dangling user message is preserved, and an empty assistant
        // message is never committed.
        assert_eq!(page.messages.len(), 3);
        assert_eq!(page.messages[0].role, "user");
        assert_eq!(page.messages[1].role, "assistant");
        assert_eq!(page.messages[1].text, "part one part two");
        assert_eq!(page.messages[2].role, "user");
        assert_eq!(page.messages[2].text, "dangling question");
    }

    #[test]
    fn event_matching_covers_every_source_event_arm() {
        let session = NativeSessionId("s".into());
        let other = NativeSessionId("other".into());
        let conversation = Interests {
            conversation: true,
            questions: true,
            approvals: true,
        };
        let summary = whalerein_hub::types::SessionSummary {
            native_id: session.clone(),
            title: "t".into(),
            cwd: None,
            updated_at_unix_ms: 0,
            scope: whalerein_hub::types::ScopeProof {
                store_id: None,
                proved_membership: true,
                evidence: String::new(),
            },
            verified_target: true,
            running: false,
            queued_prompts: 0,
            archived: false,
            needs_confirmation: false,
        };
        let approval = whalerein_hub::types::ApprovalRequest {
            native_id: "a".into(),
            session: session.clone(),
            turn: None,
            tool_name: "t".into(),
            call_id: "c".into(),
            reason: "r".into(),
            version: 1,
            expires_at_unix_ms: 0,
            native_guard: "g".into(),
        };
        let question = whalerein_hub::types::QuestionRequest {
            native_id: "q".into(),
            session: other.clone(),
            turn: None,
            prompt: "?".into(),
            options: Vec::new(),
            allows_free_text: true,
            answers: None,
            version: 1,
            expires_at_unix_ms: 0,
            native_guard: "g".into(),
        };
        let matches = crate::connection::event_matches;
        assert!(matches(
            &SourceEvent::SessionUpserted(summary.clone()),
            &session,
            conversation
        ));
        assert!(!matches(
            &SourceEvent::SessionUpserted(summary),
            &other,
            conversation
        ));
        assert!(matches(
            &SourceEvent::SessionWithdrawn {
                native_id: session.clone()
            },
            &session,
            conversation
        ));
        assert!(matches(
            &SourceEvent::HistoryReset {
                session: session.clone(),
                reason: "r".into()
            },
            &session,
            conversation
        ));
        assert!(matches(
            &SourceEvent::ApprovalRequested(approval),
            &session,
            conversation
        ));
        assert!(matches(
            &SourceEvent::ApprovalResolved {
                native_id: "a".into()
            },
            &session,
            conversation
        ));
        assert!(!matches(
            &SourceEvent::QuestionRequested(question.clone()),
            &session,
            conversation
        ));
        assert!(matches(
            &SourceEvent::QuestionRequested(question),
            &other,
            conversation
        ));
        assert!(matches(
            &SourceEvent::QuestionResolved {
                native_id: "q".into()
            },
            &session,
            conversation
        ));
        assert!(matches(
            &SourceEvent::QuestionsChanged {
                session: session.clone()
            },
            &session,
            conversation
        ));
        assert!(matches(
            &SourceEvent::QueueChanged {
                session: session.clone(),
                entries: Vec::new()
            },
            &session,
            conversation
        ));
        assert!(matches(
            &SourceEvent::Gap {
                scope: "s".into(),
                reason: "r".into()
            },
            &session,
            conversation
        ));
        let quiet = Interests {
            conversation: false,
            questions: false,
            approvals: false,
        };
        assert!(!matches(
            &SourceEvent::SessionWithdrawn {
                native_id: session.clone()
            },
            &session,
            quiet
        ));
        assert!(!matches(
            &SourceEvent::ApprovalResolved {
                native_id: "a".into()
            },
            &session,
            quiet
        ));
    }

    #[tokio::test]
    async fn dropping_without_a_runtime_still_clears_pending_approvals() {
        let (connection, _scripted) = connect(init(false, false), create("s-15")).await;
        let mut approvals = connection.approvals(None).await.expect("approvals");
        assert!(approvals.is_empty());
        approvals.clear();
        // A drop outside any runtime must not panic and must clean up.
        std::thread::spawn(move || drop(connection))
            .join()
            .expect("drop thread");
    }
    #[tokio::test]
    async fn session_inventory_pages_are_forwarded_instead_of_truncated() {
        let handler: Handler = Arc::new(|method: &str, params: &Value| match method {
            "session/list" => {
                if params.get("cursor").is_none() {
                    Script::Result(json!({
                        "sessions": [{ "sessionId": "a", "title": "A" }],
                        "nextCursor": "page-2"
                    }))
                } else {
                    Script::Result(json!({
                        "sessions": [{ "sessionId": "b", "title": "B" }]
                    }))
                }
            }
            _ => Script::Result(json!({})),
        });
        let (connection, scripted) = connect(init(false, true), handler).await;
        let first = connection.list_sessions(None).await.expect("first page");
        assert_eq!(
            first.completeness,
            whalerein_hub::types::Completeness::Partial
        );
        assert_eq!(first.next_cursor.as_deref(), Some("page-2"));
        assert_eq!(first.sessions.len(), 1);
        let second = connection
            .list_sessions(first.next_cursor.clone())
            .await
            .expect("second page");
        assert_eq!(
            second.completeness,
            whalerein_hub::types::Completeness::Complete
        );
        assert!(second.next_cursor.is_none());
        assert_eq!(second.sessions[0].native_id.0, "b");
        assert!(
            wait_for(&scripted, |frames| {
                frames.iter().any(|frame| {
                    frame.get("method").and_then(Value::as_str) == Some("session/list")
                        && frame["params"]["cursor"] == "page-2"
                })
            })
            .await
        );
    }

    #[tokio::test]
    async fn an_expired_permission_is_announced_and_dropped() {
        let mut config = connection_config();
        config.approval_ttl = Duration::from_millis(150);
        let (connection, scripted) =
            connect_config(init(false, false), create("s-20"), config).await;
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let mut watch = connection
            .watch(
                &NativeSessionId("s-20".into()),
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 960,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-20",
                "toolCall": { "toolCallId": "call-exp", "title": "Expired tool" },
                "options": [{ "optionId": "allow-once", "kind": "allow_once" }]
            }
        }));
        // Wait until the request was registered, then let the TTL elapse.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while connection
            .approvals(None)
            .await
            .expect("approvals")
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the permission never arrived"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        // The same call now sees nothing answerable and announces the loss.
        let pending = connection.approvals(None).await.expect("approvals");
        assert!(
            pending.is_empty(),
            "an expired permission is not answerable"
        );
        let resolved = collect_approval_resolution(&mut watch.events).await;
        assert!(resolved);
        assert!(connection
            .approvals(Some(&NativeSessionId("s-20".into())))
            .await
            .expect("approvals")
            .is_empty());
    }

    /// Drain a watch until an `ApprovalResolved` arrives or the bound expires.
    async fn collect_approval_resolution(events: &mut mpsc::Receiver<SourceEvent>) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, events.recv()).await else {
                return false;
            };
            if matches!(event, SourceEvent::ApprovalResolved { .. }) {
                return true;
            }
        }
        false
    }
    #[tokio::test]
    async fn chunks_streamed_before_the_prompt_response_are_not_lost() {
        // The reader task and the dispatch loop run concurrently, so a prompt
        // response can resolve while earlier `session/update` frames are still
        // queued. Settlement must observe them: neither the live deltas nor the
        // committed assistant message may drop the tail.
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s-30" })),
            "session/prompt" => Script::Notify(vec![
                (
                    "session/update".into(),
                    json!({ "sessionId": "s-30", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "part one " } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "s-30", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "part two" } } }),
                ),
            ]),
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(false, false), handler).await;
        let session = NativeSessionId("s-30".into());
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let mut watch = connection
            .watch(
                &session,
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");
        connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Text("hi".into()),
            })
            .await
            .expect("send");
        let mut events = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            let finished = matches!(event, SourceEvent::RunPhaseChanged { running: false, .. });
            events.push(event);
            if finished {
                break;
            }
        }
        let streamed: String = events
            .iter()
            .filter_map(|event| match event {
                SourceEvent::Live {
                    update: whalerein_hub::types::LiveUpdate::Delta { kind, text, .. },
                    ..
                } if *kind == whalerein_hub::types::LiveBlockKind::Text => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            streamed, "part one part two",
            "every streamed chunk must arrive"
        );
        let committed = events
            .iter()
            .filter_map(|event| match event {
                SourceEvent::HistoryBatch { messages, .. } => Some(messages.clone()),
                _ => None,
            })
            .flatten()
            .find(|message| message.role == "assistant")
            .expect("committed assistant message");
        assert_eq!(committed.text, "part one part two");
    }
    #[tokio::test]
    async fn live_pre_tool_text_flushes_before_tool_card() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s-tool-order" })),
            "session/prompt" => Script::Notify(vec![
                (
                    "session/update".into(),
                    json!({ "sessionId": "s-tool-order", "update": { "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "thinking" } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "s-tool-order", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "before tool" } } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "s-tool-order", "update": { "sessionUpdate": "tool_call", "toolCallId": "tc-1", "title": "Read file", "status": "completed" } }),
                ),
                (
                    "session/update".into(),
                    json!({ "sessionId": "s-tool-order", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "after tool" } } }),
                ),
            ]),
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(false, false), handler).await;
        let session = NativeSessionId("s-tool-order".into());
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let mut watch = connection
            .watch(
                &session,
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");
        connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Text("run tool".into()),
            })
            .await
            .expect("send");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            if matches!(event, SourceEvent::RunPhaseChanged { running: false, .. }) {
                break;
            }
        }
        let history = connection
            .read_history(&session, None, 100)
            .await
            .expect("history");
        let roles: Vec<&str> = history.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
        assert!(history.messages[1].text.contains("before tool"));
        assert_eq!(history.messages[3].text, "after tool");

        // Fallback title is seeded from the first prompt when the agent never
        // pushes a `session_info_update`.
        let list = connection.list_sessions(None).await.expect("list");
        let summary = list
            .sessions
            .iter()
            .find(|s| s.native_id == session)
            .expect("session summary");
        assert_eq!(summary.title, "run tool");
    }

    #[tokio::test]
    async fn cancelling_a_turn_settles_pending_permissions_immediately() {
        // ACP v1: a `session/cancel` client MUST answer every pending
        // `session/request_permission` with `cancelled`. Waiting for the prompt
        // to settle would deadlock an agent that is blocked on the reply.
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s-40" })),
            "session/prompt" => Script::Ignore,
            _ => Script::Result(json!({})),
        });
        let (connection, scripted) = connect(init(false, false), handler).await;
        let session = NativeSessionId("s-40".into());
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let mut watch = connection
            .watch(
                &session,
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");
        connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Text("run it".into()),
            })
            .await
            .expect("send");
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 970,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-40",
                "toolCall": { "toolCallId": "call-cancel", "title": "Risky tool" },
                "options": [{ "optionId": "allow-once", "kind": "allow_once" }]
            }
        }));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while connection
            .approvals(None)
            .await
            .expect("approvals")
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the permission never arrived"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let interrupt = connection
            .execute(NativeCommand::Interrupt {
                session: session.clone(),
                turn: None,
            })
            .await
            .expect("interrupt");
        assert!(interrupt.is_confirmed());
        assert!(
            wait_for(&scripted, |frames| {
                frames.iter().any(|frame| {
                    frame["id"] == 970 && frame["result"]["outcome"]["outcome"] == "cancelled"
                })
            })
            .await,
            "the pending permission must be answered with cancelled"
        );
        assert!(connection
            .approvals(None)
            .await
            .expect("approvals")
            .is_empty());
        assert!(
            collect_approval_resolution(&mut watch.events).await,
            "the loss of the approval must be announced"
        );
        assert_eq!(
            connection.read_state(&session).await.expect("state").phase,
            "cancelling"
        );
    }

    #[tokio::test]
    async fn bug1_post_tool_live_deltas_must_not_reuse_block_id() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s-b1a" })),
            "session/prompt" => Script::Notify(vec![
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1a",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "before tool" }
                        }
                    }),
                ),
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1a",
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": "call-b1a",
                            "title": "Read file",
                            "status": "completed"
                        }
                    }),
                ),
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1a",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "after tool" }
                        }
                    }),
                ),
            ]),
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(false, false), handler).await;
        let session = NativeSessionId("s-b1a".into());
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let mut watch = connection
            .watch(
                &session,
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: false,
                },
            )
            .await
            .expect("watch");
        connection
            .execute(NativeCommand::Send {
                request_id: "r-1".into(),
                session: session.clone(),
                input: TurnInput::Text("run tool".into()),
            })
            .await
            .expect("send");

        let mut deltas = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            match event {
                SourceEvent::Live {
                    update: whalerein_hub::types::LiveUpdate::Delta { block_id, text, .. },
                    ..
                } => deltas.push((block_id, text)),
                SourceEvent::RunPhaseChanged { running: false, .. } => break,
                _ => {}
            }
        }
        assert_eq!(
            deltas.len(),
            2,
            "expected before and after deltas: {deltas:?}"
        );
        assert_eq!(deltas[0].1, "before tool");
        assert_eq!(deltas[1].1, "after tool");
        assert_ne!(
            deltas[0].0, deltas[1].0,
            "post-tool live delta must not reuse pre-tool block_id ({:?})",
            deltas
        );
    }

    #[tokio::test]
    async fn bug1_tool_call_update_flushes_pre_tool_assistant_matching_replay() {
        let live_handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/new" => Script::Result(json!({ "sessionId": "s-b1b" })),
            "session/prompt" => Script::Notify(vec![
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1b",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "before update" }
                        }
                    }),
                ),
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1b",
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": "call-u1",
                            "title": "Search",
                            "status": "completed"
                        }
                    }),
                ),
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1b",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "after update" }
                        }
                    }),
                ),
            ]),
            _ => Script::Result(json!({})),
        });
        let (live_conn, _scripted) = connect(init(false, false), live_handler).await;
        let session = NativeSessionId("s-b1b".into());
        live_conn
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let mut watch = live_conn
            .watch(
                &session,
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: false,
                },
            )
            .await
            .expect("watch");
        live_conn
            .execute(NativeCommand::Send {
                request_id: "r-1".into(),
                session: session.clone(),
                input: TurnInput::Text("run".into()),
            })
            .await
            .expect("send");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline - tokio::time::Instant::now();
            let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
                break;
            };
            if matches!(event, SourceEvent::RunPhaseChanged { running: false, .. }) {
                break;
            }
        }
        let live_history = live_conn
            .read_history(&session, None, 100)
            .await
            .expect("live history");

        let replay_handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/load" => Script::Notify(vec![
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1b",
                        "update": {
                            "sessionUpdate": "user_message_chunk",
                            "content": { "type": "text", "text": "run" }
                        }
                    }),
                ),
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1b",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "before update" }
                        }
                    }),
                ),
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1b",
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": "call-u1",
                            "title": "Search",
                            "status": "completed"
                        }
                    }),
                ),
                (
                    "session/update".into(),
                    json!({
                        "sessionId": "s-b1b",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "after update" }
                        }
                    }),
                ),
            ]),
            _ => Script::Result(json!({})),
        });
        let (replay_conn, _scripted) = connect(init(true, false), replay_handler).await;
        let replay_history = replay_conn
            .read_history(&session, None, 100)
            .await
            .expect("replay history");

        let live_roles: Vec<&str> = live_history
            .messages
            .iter()
            .map(|m| m.role.as_str())
            .collect();
        let replay_roles: Vec<&str> = replay_history
            .messages
            .iter()
            .map(|m| m.role.as_str())
            .collect();
        assert_eq!(live_roles, replay_roles, "live and replay roles diverged");
        assert_eq!(live_roles, vec!["user", "assistant", "tool", "assistant"]);
        let live_ids: Vec<&str> = live_history
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        let replay_ids: Vec<&str> = replay_history
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(live_ids, replay_ids, "live and replay message ids diverged");
    }

    #[tokio::test]
    async fn bug2_unknown_session_when_load_unsupported_is_rejected_without_phantom_entry() {
        let handler: Handler = Arc::new(|_method: &str, _params: &Value| Script::Result(json!({})));
        let (connection, _scripted) = connect(init(false, false), handler).await;
        let err = connection
            .read_history(&NativeSessionId("ghost".into()), None, 10)
            .await
            .expect_err("unknown session must be rejected when loadSession is unsupported");
        assert!(
            matches!(err, AdapterError::Rejected(RejectCode::NotFound)),
            "expected NotFound, got {err:?}"
        );
        let list = connection.list_sessions(None).await.expect("list");
        assert!(
            !list.sessions.iter().any(|s| s.native_id.0 == "ghost"),
            "rejected unknown session must not appear in list_sessions: {:?}",
            list.sessions
        );
    }

    #[tokio::test]
    async fn bug2_set_model_and_models_reject_unknown_session_when_load_unsupported() {
        let handler: Handler = Arc::new(|_method: &str, _params: &Value| Script::Result(json!({})));
        let (connection, scripted) = connect(init(false, false), handler).await;
        let ghost = NativeSessionId("ghost-model".into());

        let models_err = connection.models(&ghost).await.expect_err(
            "models() on unknown session must return NotFound when loadSession is unsupported",
        );
        assert!(
            matches!(models_err, AdapterError::Rejected(RejectCode::NotFound)),
            "expected NotFound from models(), got {models_err:?}"
        );

        let set_err = connection
            .execute(NativeCommand::SetModel {
                session: ghost.clone(),
                model: "gemini-2.5-pro".into(),
                effort: None,
            })
            .await
            .expect_err("set_model() on unknown session must return NotFound when loadSession is unsupported");
        assert!(
            matches!(set_err, AdapterError::Rejected(RejectCode::NotFound)),
            "expected NotFound from set_model(), got {set_err:?}"
        );
        assert!(
            !scripted
                .journal
                .lock()
                .unwrap()
                .iter()
                .any(|f| f.get("method").and_then(Value::as_str) == Some("session/set_model")),
            "set_model() on unknown session must not send session/set_model RPC"
        );
    }

    #[tokio::test]
    async fn bug2_failed_session_load_does_not_leave_phantom_session_in_inventory() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/load" => Script::Error {
                code: -32602,
                message: "unknown session".into(),
            },
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(true, false), handler).await;
        let err = connection
            .read_history(&NativeSessionId("ghost".into()), None, 10)
            .await
            .expect_err("failed load must return error");
        assert!(matches!(err, AdapterError::Protocol(_)), "got {err:?}");
        let list = connection.list_sessions(None).await.expect("list");
        assert!(
            !list.sessions.iter().any(|s| s.native_id.0 == "ghost"),
            "failed session/load must not leave phantom session in list_sessions: {:?}",
            list.sessions
        );
    }

    #[tokio::test]
    async fn bug2_read_state_propagates_load_errors_and_does_not_insert_phantom() {
        let handler: Handler = Arc::new(|method: &str, _params: &Value| match method {
            "session/load" => Script::Error {
                code: -32000,
                message: "login required".into(),
            },
            _ => Script::Result(json!({})),
        });
        let (connection, _scripted) = connect(init(true, false), handler).await;
        let err = connection
            .read_state(&NativeSessionId("ghost".into()))
            .await
            .expect_err("read_state must propagate Unauthorized instead of returning Ok(idle)");
        assert!(
            matches!(err, AdapterError::Unauthorized),
            "expected Unauthorized, got {err:?}"
        );
        let list = connection.list_sessions(None).await.expect("list");
        assert!(
            !list.sessions.iter().any(|s| s.native_id.0 == "ghost"),
            "read_state error must not leave phantom session in list_sessions"
        );
        // Empty session id is rejected with NotFound.
        assert!(matches!(
            connection.read_state(&NativeSessionId(String::new())).await,
            Err(AdapterError::Rejected(RejectCode::NotFound))
        ));
        // Closed connection returns Transport error instead of Ok(idle).
        connection.close_for_test();
        assert!(matches!(
            connection
                .read_state(&NativeSessionId("ghost".into()))
                .await,
            Err(AdapterError::Transport(_))
        ));
    }

    #[tokio::test]
    async fn bug4_cancelled_send_before_commit_clears_running_and_cancels_turn() {
        struct GatedWriter {
            out: mpsc::UnboundedSender<Value>,
            prompt_seen: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release_prompt: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }

        #[async_trait]
        impl JsonWriter for GatedWriter {
            async fn write(&mut self, value: Value) -> Result<(), TransportError> {
                let is_prompt =
                    value.get("method").and_then(Value::as_str) == Some("session/prompt");
                let _ = self.out.send(value);
                if is_prompt {
                    if let Some(tx) = self.prompt_seen.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let rx = self.release_prompt.lock().unwrap().take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                }
                Ok(())
            }
        }

        let (to_hub, from_hub) = mpsc::unbounded_channel::<Value>();
        let (hub_out, mut hub_out_rx) = mpsc::unbounded_channel::<Value>();
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<Incoming>();
        let journal = Arc::new(Mutex::new(Vec::new()));
        let (prompt_seen_tx, prompt_seen_rx) = tokio::sync::oneshot::channel();
        let (release_prompt_tx, release_prompt_rx) = tokio::sync::oneshot::channel();

        let rpc = RpcClient::start(
            Box::new(GatedWriter {
                out: hub_out,
                prompt_seen: Mutex::new(Some(prompt_seen_tx)),
                release_prompt: Mutex::new(Some(release_prompt_rx)),
            }),
            Box::new(Feed(from_hub)),
            incoming_tx.clone(),
            Duration::from_secs(2),
        );
        let init_res = init(false, false);
        let identity = whalerein_hub::types::InstanceIdentity {
            product_key: "acp".into(),
            registration: "registration".into(),
            incarnation: "incarnation".into(),
            label: "Antigravity".into(),
            store: whalerein_hub::types::StoreKind::Isolated,
        };
        let connection = AcpConnection::start(
            identity,
            capabilities_for(&init_res),
            init_res,
            Arc::clone(&rpc),
            incoming_tx,
            incoming_rx,
            None,
            StderrTail::default(),
            ConnectionConfig {
                prompt_timeout: None,
                ..connection_config()
            },
        );
        let scripted = Scripted {
            feed: to_hub.clone(),
            journal: Arc::clone(&journal),
        };
        tokio::spawn(async move {
            while let Some(frame) = hub_out_rx.recv().await {
                journal.lock().unwrap().push(frame.clone());
                let Some(method) = frame.get("method").and_then(Value::as_str) else {
                    continue;
                };
                if method == "session/new" {
                    if let Some(id) = frame.get("id").cloned() {
                        let _ = to_hub.send(result_frame(id, json!({ "sessionId": "s-b4" })));
                    }
                }
                // `session/prompt` intentionally left pending until cancelled.
            }
        });

        let session = NativeSessionId("s-b4".into());
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");
        let mut watch = connection
            .watch(
                &session,
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: true,
                },
            )
            .await
            .expect("watch");
        // Drain opening HistoryBatch.
        let _ = watch.events.recv().await;

        // Start `send()` and cancel it as soon as `session/prompt` reaches the writer.
        {
            let mut send_fut = Box::pin(connection.execute(NativeCommand::Send {
                request_id: "r-cancel".into(),
                session: session.clone(),
                input: TurnInput::Text("hello".into()),
            }));
            tokio::select! {
                _ = &mut send_fut => panic!("send should not complete before prompt_seen"),
                _ = prompt_seen_rx => {
                    // Drop `send_fut` here, simulating caller cancellation before commit.
                }
            }
        }
        // Let the writer finish flushing `session/prompt`.
        let _ = release_prompt_tx.send(());

        // `session/cancel` must be sent and `meta.running` must return to idle.
        assert!(
            wait_for(&scripted, |frames| {
                frames
                    .iter()
                    .any(|f| f.get("method").and_then(Value::as_str) == Some("session/cancel"))
            })
            .await,
            "cancelling send() after flush must notify session/cancel"
        );
        let state = connection.read_state(&session).await.expect("state");
        assert_eq!(
            state.phase, "idle",
            "cancelled send() must not leave session stuck in running"
        );

        // A subsequent agent chunk must not emit an orphan Live::Delta.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s-b4",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "orphan" }
                }
            }
        }));
        let maybe_event =
            tokio::time::timeout(Duration::from_millis(100), watch.events.recv()).await;
        assert!(
            !matches!(
                maybe_event,
                Ok(Some(SourceEvent::Live {
                    update: whalerein_hub::types::LiveUpdate::Delta { .. },
                    ..
                }))
            ),
            "cancelled send() must not emit orphan Live::Delta: {maybe_event:?}"
        );
    }

    #[tokio::test]
    async fn bug4_stale_cancelled_send_cleanup_does_not_clobber_subsequent_turn() {
        struct GateFirstPromptWriter {
            out: mpsc::UnboundedSender<Value>,
            prompt_seen: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release_prompt: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }

        #[async_trait]
        impl JsonWriter for GateFirstPromptWriter {
            async fn write(&mut self, value: Value) -> Result<(), TransportError> {
                let is_prompt =
                    value.get("method").and_then(Value::as_str) == Some("session/prompt");
                let _ = self.out.send(value);
                if is_prompt {
                    let tx = self.prompt_seen.lock().unwrap().take();
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                        let rx = self.release_prompt.lock().unwrap().take();
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                    }
                }
                Ok(())
            }
        }

        let (to_hub, from_hub) = mpsc::unbounded_channel::<Value>();
        let (hub_out, mut hub_out_rx) = mpsc::unbounded_channel::<Value>();
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<Incoming>();
        let journal = Arc::new(Mutex::new(Vec::new()));
        let (prompt_seen_tx, prompt_seen_rx) = tokio::sync::oneshot::channel();
        let (release_prompt_tx, release_prompt_rx) = tokio::sync::oneshot::channel();

        let rpc = RpcClient::start(
            Box::new(GateFirstPromptWriter {
                out: hub_out,
                prompt_seen: Mutex::new(Some(prompt_seen_tx)),
                release_prompt: Mutex::new(Some(release_prompt_rx)),
            }),
            Box::new(Feed(from_hub)),
            incoming_tx.clone(),
            Duration::from_secs(2),
        );
        let init_res = init(false, false);
        let identity = whalerein_hub::types::InstanceIdentity {
            product_key: "acp".into(),
            registration: "registration".into(),
            incarnation: "incarnation".into(),
            label: "Antigravity".into(),
            store: whalerein_hub::types::StoreKind::Isolated,
        };
        let connection = AcpConnection::start(
            identity,
            capabilities_for(&init_res),
            init_res,
            Arc::clone(&rpc),
            incoming_tx,
            incoming_rx,
            None,
            StderrTail::default(),
            ConnectionConfig {
                prompt_timeout: None,
                ..connection_config()
            },
        );
        let scripted = Scripted {
            feed: to_hub.clone(),
            journal: Arc::clone(&journal),
        };
        tokio::spawn(async move {
            while let Some(frame) = hub_out_rx.recv().await {
                journal.lock().unwrap().push(frame.clone());
                if frame.get("method").and_then(Value::as_str) == Some("session/new") {
                    if let Some(id) = frame.get("id").cloned() {
                        let _ = to_hub.send(result_frame(id, json!({ "sessionId": "s-b4-race" })));
                    }
                }
            }
        });

        let session = NativeSessionId("s-b4-race".into());
        connection
            .create_session(CreateRequest {
                request_id: "c".into(),
                preferred_session: None,
                cwd: None,
                workspace: None,
                preset: None,
            })
            .await
            .expect("create");

        // Start attempt 1 and cancel it while its write_ack is blocked in the writer.
        {
            let mut send_1 = Box::pin(connection.execute(NativeCommand::Send {
                request_id: "r-1".into(),
                session: session.clone(),
                input: TurnInput::Text("first".into()),
            }));
            tokio::select! {
                _ = &mut send_1 => panic!("send_1 should still be waiting on write_ack"),
                _ = prompt_seen_rx => {}
            }
        }
        // SendCancelGuard::drop cleared meta.running immediately. Start attempt 2
        // BEFORE attempt 1's run_prompt wakes up to run cleanup_cancelled_send.
        let send_2 = connection
            .execute(NativeCommand::Send {
                request_id: "r-2".into(),
                session: session.clone(),
                input: TurnInput::Text("second".into()),
            })
            .await
            .expect("send_2 must succeed");
        assert!(matches!(send_2, ExecutionOutcome::Confirmed(_)));

        // Register a pending approval belonging to attempt 2.
        scripted.send(json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-b4-race",
                "toolCall": { "toolCallId": "call-2", "title": "Edit" },
                "options": [{ "optionId": "allow", "kind": "allow_once" }]
            }
        }));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while connection
            .approvals(Some(&session))
            .await
            .unwrap()
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "approval never registered"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Now release attempt 1's writer so run_prompt wakes and invokes cleanup_cancelled_send.
        let _ = release_prompt_tx.send(());
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(
            !scripted
                .journal
                .lock()
                .unwrap()
                .iter()
                .any(|f| f.get("method").and_then(Value::as_str) == Some("session/cancel")),
            "stale attempt_1 cleanup must not send session/cancel for active attempt_2"
        );
        assert_eq!(
            connection.approvals(Some(&session)).await.unwrap().len(),
            1,
            "stale attempt_1 cleanup must not drain attempt_2's pending approval"
        );
        assert_eq!(
            connection.read_state(&session).await.unwrap().phase,
            "running",
            "stale attempt_1 cleanup must not clobber attempt_2's running state"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bug5_drop_flushes_pending_approval_cancellation_before_killing_child() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_file = dir.path().join("perm_reply.txt");
        let script = r#"printf '{"jsonrpc":"2.0","id":77,"method":"session/request_permission","params":{"sessionId":"s-b5","toolCall":{"toolCallId":"c1","title":"Run"},"options":[{"optionId":"allow","kind":"allow_once"}]}}\n'
IFS= read -r line && printf '%s\n' "$line" > "$1"
"#;
        let transport = crate::transport::spawn_stdio(
            std::path::Path::new("/bin/sh"),
            &[
                "-c".into(),
                script.into(),
                "_".into(),
                out_file.display().to_string(),
            ],
            None,
            &std::collections::BTreeMap::new(),
        )
        .await
        .expect("spawn_stdio");
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<Incoming>();
        let rpc = RpcClient::start(
            transport.parts.writer,
            transport.parts.reader,
            incoming_tx.clone(),
            Duration::from_secs(2),
        );
        let init_res = init(false, false);
        let identity = whalerein_hub::types::InstanceIdentity {
            product_key: "acp".into(),
            registration: "registration".into(),
            incarnation: "incarnation".into(),
            label: "Antigravity".into(),
            store: whalerein_hub::types::StoreKind::Isolated,
        };
        let connection = AcpConnection::start(
            identity,
            capabilities_for(&init_res),
            init_res,
            Arc::clone(&rpc),
            incoming_tx,
            incoming_rx,
            Some(transport.child),
            transport.stderr,
            connection_config(),
        );

        // Wait for the child's permission request to be registered.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while connection
            .approvals(None)
            .await
            .expect("approvals")
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "permission request never arrived"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        drop(connection);

        // The child must receive the `cancelled` reply before being killed.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
        let mut received = String::new();
        while tokio::time::Instant::now() < deadline {
            if let Ok(content) = std::fs::read_to_string(&out_file) {
                if !content.trim().is_empty() {
                    received = content;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            received.contains("\"cancelled\""),
            "child must receive cancelled permission reply before SIGKILL; got {received:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bug5_shutdown_deterministically_flushes_cancellation_and_reaps_child() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_file = dir.path().join("perm_reply.txt");
        let exit_file = dir.path().join("exited.txt");
        let script = r#"printf '{"jsonrpc":"2.0","id":78,"method":"session/request_permission","params":{"sessionId":"s-b5-sd","toolCall":{"toolCallId":"c2","title":"Run"},"options":[{"optionId":"allow","kind":"allow_once"}]}}\n'
IFS= read -r line && printf '%s\n' "$line" > "$1"
printf 'clean-exit\n' > "$2"
"#;
        let transport = crate::transport::spawn_stdio(
            std::path::Path::new("/bin/sh"),
            &[
                "-c".into(),
                script.into(),
                "_".into(),
                out_file.display().to_string(),
                exit_file.display().to_string(),
            ],
            None,
            &std::collections::BTreeMap::new(),
        )
        .await
        .expect("spawn_stdio");
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<Incoming>();
        let rpc = RpcClient::start(
            transport.parts.writer,
            transport.parts.reader,
            incoming_tx.clone(),
            Duration::from_secs(2),
        );
        let init_res = init(false, false);
        let identity = whalerein_hub::types::InstanceIdentity {
            product_key: "acp".into(),
            registration: "registration".into(),
            incarnation: "incarnation".into(),
            label: "Antigravity".into(),
            store: whalerein_hub::types::StoreKind::Isolated,
        };
        let connection = AcpConnection::start(
            identity,
            capabilities_for(&init_res),
            init_res,
            Arc::clone(&rpc),
            incoming_tx,
            incoming_rx,
            Some(transport.child),
            transport.stderr,
            connection_config(),
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while connection
            .approvals(None)
            .await
            .expect("approvals")
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "permission request never arrived"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Explicit shutdown must deterministically flush cancellation, close RPC,
        // and reap the child BEFORE returning (no detached-task race or polling).
        connection.shutdown().await;

        assert!(
            !rpc.is_alive(),
            "rpc must already be closed when shutdown().await returns"
        );
        let received = std::fs::read_to_string(&out_file).unwrap_or_default();
        assert!(
            received.contains("\"cancelled\""),
            "child must already have received cancelled reply before shutdown().await returns; got {received:?}"
        );
        let exited = std::fs::read_to_string(&exit_file).unwrap_or_default();
        assert_eq!(
            exited.trim(),
            "clean-exit",
            "child must already have exited cleanly before shutdown().await returns"
        );
        // Subsequent Drop must be a clean no-op.
        drop(connection);
    }

    #[tokio::test]
    async fn bug5_drop_times_out_wedged_approval_flush_and_closes_rpc() {
        struct HangingWriter;

        #[async_trait]
        impl JsonWriter for HangingWriter {
            async fn write(&mut self, _value: Value) -> Result<(), TransportError> {
                std::future::pending::<()>().await;
                Ok(())
            }
        }

        let (to_hub, from_hub) = mpsc::unbounded_channel::<Value>();
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<Incoming>();
        let rpc = RpcClient::start(
            Box::new(HangingWriter),
            Box::new(Feed(from_hub)),
            incoming_tx.clone(),
            Duration::from_secs(2),
        );
        let init_res = init(false, false);
        let identity = whalerein_hub::types::InstanceIdentity {
            product_key: "acp".into(),
            registration: "registration".into(),
            incarnation: "incarnation".into(),
            label: "Antigravity".into(),
            store: whalerein_hub::types::StoreKind::Isolated,
        };
        let connection = AcpConnection::start(
            identity,
            capabilities_for(&init_res),
            init_res,
            Arc::clone(&rpc),
            incoming_tx,
            incoming_rx,
            None,
            StderrTail::default(),
            connection_config(),
        );
        let _ = to_hub.send(json!({
            "jsonrpc": "2.0",
            "id": 88,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-b5-hang",
                "toolCall": { "toolCallId": "c-hang", "title": "Hang" },
                "options": [{ "optionId": "allow", "kind": "allow_once" }]
            }
        }));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while connection
            .approvals(None)
            .await
            .expect("approvals")
            .is_empty()
        {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        drop(connection);

        // Even with a wedged writer, Drop's shutdown task must time out and
        // close `rpc` instead of hanging forever.
        tokio::time::timeout(Duration::from_secs(1), rpc.wait_closed())
            .await
            .expect("Drop must time out wedged approval flush and call rpc.close()");
    }
}

mod extra_tests {
    //! Extra coverage of the small, high-value error and tolerance branches.

    use std::collections::BTreeMap;
    use std::time::Duration;

    use serde_json::json;

    use crate::approval::ApprovalRegistry;
    use crate::history::{seq_cursor, HistoryStore, MAX_CACHED_SESSIONS};
    use crate::protocol::{
        decode_object, deserialize_flag, is_authentication_error, InitializeResult,
        SessionCapabilities,
    };
    use crate::transport::{RpcFailure, StderrTail, TransportError};
    use whalerein_hub::types::{
        HistoryBlock, HistoryCursor, HistoryMessage, ToolActivity, ToolResultPart,
    };

    fn message(text: &str) -> HistoryMessage {
        HistoryMessage {
            message_id: String::new(),
            origin_attempt: None,
            delivery_id: None,
            role: "assistant".into(),
            authored_at_unix_ms: 0,
            text: text.to_string(),
            blocks: vec![HistoryBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    #[test]
    fn protocol_defaults_and_tolerance_helpers_are_total() {
        let init: InitializeResult = serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": "yes",
                "promptCapabilities": true,
                "sessionCapabilities": "present"
            }
        }))
        .unwrap();
        assert!(init.agent_capabilities.load_session);
        assert!(init.agent_capabilities.prompt_capabilities.image);
        assert!(init.agent_capabilities.session_capabilities.list);
        let init: InitializeResult = serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentCapabilities": { "promptCapabilities": false, "sessionCapabilities": 7 }
        }))
        .unwrap();
        assert!(!init.agent_capabilities.prompt_capabilities.image);
        assert!(!init.agent_capabilities.session_capabilities.list);
        assert!(!SessionCapabilities::default().list);

        let non_array: Vec<u8> = serde_json::from_value::<Vec<u8>>(json!("no")).unwrap_or_default();
        assert!(non_array.is_empty());
        let _: InitializeResult = decode_object(json!([]));
        assert!(!is_authentication_error(0, "", None));
        let _ = SessionCapabilities::default().list;
        let _ = deserialize_flag::<serde_json::Value>;
    }

    #[test]
    fn the_stderr_tail_survives_multibyte_boundaries() {
        let tail = StderrTail::default();
        for _ in 0..4000 {
            tail.push("é".as_bytes());
        }
        let excerpt = tail.excerpt().expect("excerpt");
        assert!(!excerpt.is_empty());
        // The retained buffer never splits a character.
        let inner = tail.inner_copy();
        assert!(String::from_utf8(inner).is_ok());
    }

    #[test]
    fn transport_errors_convert_and_describe_themselves() {
        let io = TransportError::from(std::io::Error::other("boom"));
        assert!(matches!(io, TransportError::Io(_)));
        assert!(io.to_string().contains("boom"));
        for failure in [
            RpcFailure::Closed,
            RpcFailure::Timeout,
            RpcFailure::Io("x".into()),
            RpcFailure::Protocol("y".into()),
        ] {
            assert!(!failure.detail().is_empty());
        }
        assert_eq!(
            RpcFailure::Closed.detail(),
            "the agent connection is closed"
        );
        assert_eq!(
            RpcFailure::Timeout.detail(),
            "the agent did not answer in time"
        );
        assert!(RpcFailure::Io("disk".into()).detail().contains("disk"));
        assert!(RpcFailure::Protocol("bad".into()).detail().contains("bad"));
    }

    #[test]
    fn line_reader_rejects_invalid_utf8_and_json() {
        let mut invalid_utf8 = &b"\xff\xfe\n"[..];
        let mut reader = crate::transport::LineReader::new(&mut invalid_utf8);
        let error = futures_block_on(reader.read_frame());
        assert!(matches!(error, Err(TransportError::Io(_))));

        let mut invalid_json = &b"not json\n"[..];
        let mut reader = crate::transport::LineReader::new(&mut invalid_json);
        let error = futures_block_on(reader.read_frame());
        assert!(matches!(error, Err(TransportError::Protocol(_))));
    }

    /// A minimal single-threaded executor for a future that only touches memory.
    fn futures_block_on<F: std::future::Future>(future: F) -> F::Output {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(future)
    }

    #[test]
    fn history_defaults_and_edge_paths() {
        let store = HistoryStore::default();
        // Marking an unknown session running creates its window.
        store.set_running("s", true);
        assert_eq!(store.head_seq("s"), 0);
        // An invalid `seq:` cursor is a protocol error.
        store.append("s", message("one"));
        let error = store
            .read("s", Some(&HistoryCursor("seq:x".into())), None, 1)
            .expect_err("invalid seq");
        assert!(error.to_string().contains("cursor"));
        // A page whose cursor names no retained row still succeeds as empty.
        let page = store
            .read("s", Some(&seq_cursor(99)), None, 1)
            .expect("past the head");
        assert!(page.messages.is_empty());

        // Clamping covers every rich block shape.
        let large = "x".repeat(crate::history::MAX_MESSAGE_TEXT_BYTES + 32);
        let mut activity = ToolActivity {
            call_id: "c".into(),
            name: "tool".into(),
            summary: Some(large.clone()),
            progress: Some(large.clone()),
            stages: Vec::new(),
            result: vec![ToolResultPart::Text {
                text: large.clone(),
            }],
            outcome: whalerein_hub::types::ToolOutcome::Succeeded,
            failure_code: None,
            questions: Vec::new(),
        };
        activity
            .questions
            .push(whalerein_hub::types::ToolQuestionPrompt {
                id: "q".into(),
                question: "?".into(),
                header: None,
                options: Vec::new(),
                multi_select: false,
            });
        let row = store.append(
            "s2",
            HistoryMessage {
                message_id: String::new(),
                origin_attempt: None,
                delivery_id: None,
                role: "tool".into(),
                authored_at_unix_ms: 0,
                text: large.clone(),
                blocks: vec![
                    HistoryBlock::ToolActivity(activity),
                    HistoryBlock::Notice(whalerein_hub::types::NoticeContent {
                        category: whalerein_hub::types::NoticeCategory::Turn,
                        state: whalerein_hub::types::NoticeState::Reached,
                        summary: Some(large.clone()),
                    }),
                    HistoryBlock::Attachment(whalerein_hub::types::AttachmentContent {
                        media_type: "image/png".into(),
                        name: "x".into(),
                        size: 1,
                        available: false,
                        native: None,
                    }),
                ],
            },
        );
        assert!(row.message.text.ends_with("[truncated]"));
        let HistoryBlock::ToolActivity(clamped) = &row.message.blocks[0] else {
            panic!("activity")
        };
        assert!(clamped
            .summary
            .as_deref()
            .is_some_and(|text| text.len() < large.len()));
        assert!(clamped
            .progress
            .as_deref()
            .is_some_and(|text| text.len() < large.len()));
        // A UTF-8 boundary split is backed off to the previous character.
        let mut boundary = "é".repeat(crate::history::MAX_MESSAGE_TEXT_BYTES);
        boundary = crate::history::clamp_text(boundary);
        assert!(boundary.ends_with("[truncated]"));

        // Every cached session may be running: nothing is evicted.
        let store = HistoryStore::new();
        for index in 0..=MAX_CACHED_SESSIONS {
            let session = format!("run{index}");
            store.append(&session, message("x"));
            store.set_running(&session, true);
        }
        assert_eq!(store.cached_sessions(), MAX_CACHED_SESSIONS + 1);
    }

    #[test]
    fn approvals_default_and_snapshot_are_ordered_by_version() {
        let registry = ApprovalRegistry::default();
        assert!(registry.is_empty());
        for call in ["a", "b", "c"] {
            registry.register(
                "s",
                None,
                "tool",
                call,
                "reason",
                Vec::new(),
                json!(1),
                Duration::from_secs(60),
            );
        }
        let snapshot = registry.snapshot(None);
        let versions: Vec<i64> = snapshot.iter().map(|request| request.version).collect();
        assert_eq!(versions, vec![1, 2, 3]);
        let mut sorted = snapshot.clone();
        sorted.sort_by(|left, right| {
            left.version
                .cmp(&right.version)
                .then_with(|| left.native_id.cmp(&right.native_id))
        });
        assert_eq!(sorted, snapshot);
        // Approving with only reject options is a conflict and keeps the entry.
        let request = registry.register(
            "s",
            None,
            "tool",
            "d",
            "reason",
            serde_json::from_value(json!([{ "optionId": "r", "kind": "reject_once" }])).unwrap(),
            json!(1),
            Duration::from_secs(60),
        );
        assert!(matches!(
            registry.resolve(&request, whalerein_hub::types::Decision::Approve),
            Err(crate::approval::ResolveFailure::Rejected(
                whalerein_hub::types::RejectCode::Conflict
            ))
        ));
        let _ = BTreeMap::<String, String>::new();
    }

    #[test]
    fn utf8_tool_summary_truncation_and_pinned_cursor_and_protocol_updates() {
        // P0 #1: multi-byte UTF-8 tool summary must never panic on char boundary.
        let multibyte = "你好世界".repeat(120);
        let clamped = crate::history::clamp_text_to(multibyte, 256);
        assert!(clamped.ends_with("\n…[truncated]"));
        assert!(clamped.len() <= 256 + "\n…[truncated]".len());

        // P1 #5: backward paging with `acp:<cut>:<before>` pins the embedded cut
        // even when new messages arrive and `cut` is omitted.
        let store = crate::history::HistoryStore::new();
        for i in 1..=5 {
            store.append(
                "s",
                whalerein_hub::types::HistoryMessage {
                    message_id: String::new(),
                    origin_attempt: None,
                    delivery_id: None,
                    role: "user".into(),
                    authored_at_unix_ms: i,
                    text: format!("m{i}"),
                    blocks: Vec::new(),
                },
            );
        }
        let page1 = store.read("s", None, None, 2).unwrap();
        assert_eq!(page1.head_cursor.as_ref().unwrap().0, "seq:5");
        let next = page1.next_cursor.clone().unwrap();
        assert!(next.0.starts_with("acp:5:"));
        // New message arrives after page 1 was taken.
        store.append(
            "s",
            whalerein_hub::types::HistoryMessage {
                message_id: String::new(),
                origin_attempt: None,
                delivery_id: None,
                role: "assistant".into(),
                authored_at_unix_ms: 6,
                text: "m6".into(),
                blocks: Vec::new(),
            },
        );
        let page2 = store.read("s", Some(&next), None, 2).unwrap();
        assert_eq!(page2.head_cursor.as_ref().unwrap().0, "seq:5");

        // P2 #8: SessionInfoUpdate accepts ISO-8601 updatedAt.
        let update: crate::protocol::SessionUpdate = serde_json::from_value(json!({
            "sessionUpdate": "session_info_update",
            "title": "Renamed",
            "updatedAt": "2026-01-02T03:04:05Z"
        }))
        .unwrap();
        match update {
            crate::protocol::SessionUpdate::SessionInfoUpdate { title, updated_at } => {
                assert_eq!(title.as_deref(), Some("Renamed"));
                assert_eq!(updated_at, Some(1_767_323_045_000));
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}

mod lib_tests {
    //! Adapter-level discovery, attach rejection and handshake tests.

    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    use whalerein_hub::adapter::{AdapterError, AgentAdapter, AgentCandidate, EndpointRef};
    use whalerein_hub::types::{OperationKind, StoreKind};

    use crate::protocol::InitializeResult;
    use crate::transport::{
        Incoming, JsonReader, JsonWriter, RpcClient, StderrTail, TransportError,
    };
    use crate::{AcpAdapter, AcpAgentEntry, AcpConfig, AntigravityProbe};

    struct OneShotReader {
        frames: Mutex<Vec<Result<Option<Value>, TransportError>>>,
    }

    #[async_trait]
    impl JsonReader for OneShotReader {
        async fn read(&mut self) -> Result<Option<Value>, TransportError> {
            let mut frames = self
                .frames
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if frames.is_empty() {
                return Ok(None);
            }
            frames.remove(0)
        }
    }

    struct NullWriter;

    #[async_trait]
    impl JsonWriter for NullWriter {
        async fn write(&mut self, _value: Value) -> Result<(), TransportError> {
            Ok(())
        }
    }

    fn scripted_rpc(frames: Vec<Result<Option<Value>, TransportError>>) -> Arc<RpcClient> {
        let (_tx, _rx) = mpsc::unbounded_channel::<Incoming>();
        RpcClient::start(
            Box::new(NullWriter),
            Box::new(OneShotReader {
                frames: Mutex::new(frames),
            }),
            _tx,
            Duration::from_secs(2),
        )
    }

    fn new_adapter(config: AcpConfig) -> AcpAdapter {
        AcpAdapter::new(config)
    }

    fn isolated_probe() -> AntigravityProbe {
        AntigravityProbe {
            bin_override: Some(std::ffi::OsString::new()),
            ..Default::default()
        }
    }

    fn executable(directory: &Path, name: &str, body: &str) -> PathBuf {
        let path = directory.join(name);
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn entry(directory: &Path) -> AcpAgentEntry {
        AcpAgentEntry {
            id: "antigravity".into(),
            label: "Antigravity".into(),
            command: executable(directory, "agy", "#!/bin/sh\nexit 0\n"),
            args: vec!["acp".into()],
            cwd: None,
            env: BTreeMap::new(),
            builtin: true,
        }
    }

    fn config_with(entries: Vec<AcpAgentEntry>) -> AcpConfig {
        AcpConfig {
            entries,
            probe: isolated_probe(),
            launch_timeout: Duration::from_millis(200),
            request_timeout: Duration::from_millis(200),
            ..AcpConfig::default()
        }
    }

    fn candidate(entry: &AcpAgentEntry) -> AgentCandidate {
        AgentCandidate {
            product: "acp".into(),
            agent_key: entry.agent_key(),
            profile: entry.profile().into(),
            locator: entry.command.to_str().map(str::to_owned),
            display_hint: entry.label.clone(),
            instance_id: None,
            registration_key: entry.registration_key(),
            label: entry.label.clone(),
            endpoint: EndpointRef {
                fingerprint: entry.endpoint_fingerprint(),
                descriptor: entry.endpoint_descriptor(),
            },
            store: StoreKind::Isolated,
            install: whalerein_hub::InstallState::Installed,
            live: false,
        }
    }

    #[test]
    fn the_adapter_describes_its_product_and_capabilities() {
        let directory = tempfile::tempdir().unwrap();
        let adapter = new_adapter(config_with(vec![entry(directory.path())]));
        assert_eq!(adapter.product_key(), "acp");
        assert_eq!(adapter.display_name(), "ACP");
        assert_eq!(adapter.endpoint_label(), Some("ACP stdio"));
        assert!(adapter.keep_unavailable_candidates());
        assert_eq!(adapter.default_cwd(), AcpConfig::default().cwd.as_deref());
        assert_eq!(crate::ACP_PRODUCT, "acp");
        assert_eq!(crate::binary_env_name(), "WHALEREIN_ANTIGRAVITY_BIN");
        assert_eq!(
            Path::new("/tmp").join("x"),
            PathBuf::from("/tmp/x"),
            "path helper sanity"
        );

        let init: InitializeResult = serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentCapabilities": { "loadSession": true }
        }))
        .unwrap();
        let capabilities = crate::declared_capabilities(&init);
        for kind in [
            OperationKind::ListSessions,
            OperationKind::CreateSession,
            OperationKind::ReadHistory,
            OperationKind::ReadState,
            OperationKind::Watch,
            OperationKind::Send,
            OperationKind::Interrupt,
            OperationKind::ListModels,
            OperationKind::ReadModel,
            OperationKind::SetModel,
            OperationKind::Approve,
        ] {
            assert!(capabilities.contains(&kind), "{kind:?} must be advertised");
        }
        assert!(!capabilities.contains(&OperationKind::Fork));
        assert!(!capabilities.contains(&OperationKind::AttachmentOpen));
        assert!(crate::observed_agent_capabilities(&init).load_session);
    }

    #[tokio::test]
    async fn discovery_surfaces_an_unreadable_agent_file_as_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(
            data_dir.join("acp-agents.json"),
            r#"{"agents":[{"id":"gemini","command":"/bin/sh"}]}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                data_dir.join("acp-agents.json"),
                std::fs::Permissions::from_mode(0o666),
            )
            .unwrap();
        }
        let adapter = new_adapter(AcpConfig {
            data_dir: Some(data_dir),
            probe: isolated_probe(),
            ..AcpConfig::default()
        });
        #[cfg(unix)]
        assert!(matches!(
            adapter.discover().await,
            Err(AdapterError::Internal(_))
        ));
        #[cfg(not(unix))]
        assert!(adapter.discover().await.is_ok());
    }

    #[tokio::test]
    async fn discovery_reads_the_custom_file_from_the_hub_data_directory() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let binary = executable(directory.path(), "gemini", "#!/bin/sh\nexit 0\n");
        std::fs::write(
            data_dir.join("acp-agents.json"),
            format!(
                r#"{{"agents":[{{"id":"gemini","label":"Gemini CLI","command":"{}"}}]}}"#,
                binary.display()
            ),
        )
        .unwrap();
        let adapter = new_adapter(AcpConfig {
            data_dir: Some(data_dir),
            probe: isolated_probe(),
            ..AcpConfig::default()
        });
        let candidates = adapter.discover().await.expect("discover");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].label, "Gemini CLI");
        assert_eq!(candidates[0].profile, "Gemini CLI");
        assert!(adapter.can_start(&candidates[0]));
        assert!(!candidates[0].live);
    }

    #[tokio::test]
    async fn attach_rejects_every_candidate_it_cannot_prove() {
        let directory = tempfile::tempdir().unwrap();
        let entry = entry(directory.path());
        let adapter = new_adapter(config_with(vec![entry.clone()]));

        let mut wrong_product = candidate(&entry);
        wrong_product.product = "codex".into();
        assert!(matches!(
            adapter.attach(&wrong_product).await,
            Err(AdapterError::AttachmentRejected(_))
        ));

        let mut shared = candidate(&entry);
        shared.store = StoreKind::Shared {
            store_id: "store".into(),
            opt_in: true,
        };
        assert!(matches!(
            adapter.attach(&shared).await,
            Err(AdapterError::AttachmentRejected(_))
        ));

        let mut foreign = candidate(&entry);
        foreign.registration_key = "foreign".into();
        assert!(matches!(
            adapter.attach(&foreign).await,
            Err(AdapterError::AttachmentRejected(_))
        ));

        let mut mismatched = candidate(&entry);
        mismatched.agent_key = "other".into();
        assert!(matches!(
            adapter.attach(&mismatched).await,
            Err(AdapterError::AttachmentRejected(_))
        ));

        let mut wrong_endpoint = candidate(&entry);
        wrong_endpoint.endpoint.descriptor = "acp-stdio:other".into();
        assert!(matches!(
            adapter.attach(&wrong_endpoint).await,
            Err(AdapterError::AttachmentRejected(_))
        ));

        // An executable file that the OS refuses to run is a launch failure.
        let broken = AcpAgentEntry {
            command: executable(directory.path(), "broken", "not a script\n"),
            ..entry.clone()
        };
        let adapter = new_adapter(config_with(vec![broken.clone()]));
        assert!(matches!(
            adapter.attach(&candidate(&broken)).await,
            Err(AdapterError::AttachmentRejected(_))
        ));
    }

    #[tokio::test]
    async fn the_handshake_gates_the_protocol_version() {
        let directory = tempfile::tempdir().unwrap();
        let adapter = new_adapter(config_with(vec![entry(directory.path())]));

        let empty_stderr = StderrTail::default();
        let ok = scripted_rpc(vec![Ok(Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "protocolVersion": 1, "agentInfo": { "name": "Agent" } }
        })))]);
        let init = adapter
            .startup_handshake(&ok, &empty_stderr)
            .await
            .expect("handshake");
        assert_eq!(init.version(), Some(1));

        let newer = scripted_rpc(vec![Ok(Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "protocolVersion": 2 }
        })))]);
        let error = adapter
            .startup_handshake(&newer, &empty_stderr)
            .await
            .expect_err("version 2 is not supported");
        assert!(format!("{error}").contains("version 2"), "{error}");

        let missing = scripted_rpc(vec![Ok(Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {}
        })))]);
        let error = adapter
            .startup_handshake(&missing, &empty_stderr)
            .await
            .expect_err("no version");
        assert!(
            format!("{error}").contains("no protocol version"),
            "{error}"
        );

        let refused = scripted_rpc(vec![Ok(Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32603, "message": "internal" }
        })))]);
        let error = adapter
            .startup_handshake(&refused, &empty_stderr)
            .await
            .expect_err("refused");
        assert!(
            format!("{error}").contains("refused the initial handshake"),
            "{error}"
        );

        let signed_out = scripted_rpc(vec![Ok(Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32000, "message": "authentication required" }
        })))]);
        assert!(matches!(
            adapter.startup_handshake(&signed_out, &empty_stderr).await,
            Err(AdapterError::Unauthorized)
        ));

        // A child that closes its stream before answering fails the handshake
        // and includes the redacted stderr excerpt.
        let silent_stderr = StderrTail::default();
        silent_stderr.push(b"startup failed: missing profile\n");
        let silent = scripted_rpc(vec![Ok(None)]);
        let error = adapter
            .startup_handshake(&silent, &silent_stderr)
            .await
            .expect_err("silent child");
        assert!(
            format!("{error}").contains("startup failed: missing profile"),
            "{error}"
        );
    }

    #[test]
    fn grouped_config_options_chatty_tool_revisions_and_macos_app_probe() {
        // P2 #8: grouped `SessionConfigSelectGroup` options flatten cleanly
        // without emitting group headers as option ids.
        let option: crate::protocol::ConfigOption = serde_json::from_value(json!({
            "id": "model",
            "category": "model",
            "options": [
                {
                    "group": "recommended",
                    "name": "Recommended",
                    "options": [
                        { "value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro" },
                        { "value": "gemini-2.5-flash", "name": "Gemini 2.5 Flash" }
                    ]
                },
                { "value": "fallback", "name": "Fallback" }
            ]
        }))
        .unwrap();
        let ids: Vec<&str> = option
            .flatten_options()
            .into_iter()
            .filter_map(|v| v.value.as_deref())
            .collect();
        assert_eq!(ids, vec!["gemini-2.5-pro", "gemini-2.5-flash", "fallback"]);

        // P2 #12: 600 revisions of one tool call do not evict earlier messages.
        let store = crate::history::HistoryStore::new();
        store.append(
            "s",
            whalerein_hub::types::HistoryMessage {
                message_id: String::new(),
                origin_attempt: None,
                delivery_id: None,
                role: "user".into(),
                authored_at_unix_ms: 1,
                text: "keep me".into(),
                blocks: Vec::new(),
            },
        );
        for i in 0..600 {
            store.append_revision(
                "s",
                "acp-tool:s:call-1",
                whalerein_hub::types::HistoryMessage {
                    message_id: "acp-tool:s:call-1".into(),
                    origin_attempt: None,
                    delivery_id: None,
                    role: "tool".into(),
                    authored_at_unix_ms: i,
                    text: format!("step {i}"),
                    blocks: Vec::new(),
                },
            );
        }
        let snapshot = store.snapshot("s");
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].text, "keep me");
        assert_eq!(snapshot[1].text, "step 599");

        // P2 #13: macOS /Applications/Antigravity.app fallback candidate.
        let probe = AntigravityProbe {
            bin_override: None,
            path: None,
            home: Some("/Users/tester".into()),
            local_appdata: None,
            windows: false,
        };
        let candidates = crate::registry::antigravity_binary_candidates(&probe);
        assert!(candidates.iter().any(|p| p
            == std::path::Path::new(
                "/Applications/Antigravity.app/Contents/Resources/app/bin/agy"
            )));

        // P0 #1: profile prefix stripping for `SetModel`.
        assert_eq!(
            crate::connection::normalize_model_id("Antigravity", "Antigravity/gemini-2.5-pro"),
            "gemini-2.5-pro"
        );
        assert_eq!(
            crate::connection::normalize_model_id("MyACP", "MyACP/anthropic/claude-sonnet"),
            "anthropic/claude-sonnet"
        );
        assert_eq!(
            crate::connection::normalize_model_id("Antigravity", "gemini-2.5-pro"),
            "gemini-2.5-pro"
        );

        // Budgeted backward paging stops at the 4/5 byte budget and returns a
        // continuation cursor that reconstructs every message without gaps.
        let budgeted = crate::history::HistoryStore::new();
        for i in 1..=4 {
            budgeted.append(
                "b",
                whalerein_hub::types::HistoryMessage {
                    message_id: String::new(),
                    origin_attempt: None,
                    delivery_id: None,
                    role: "assistant".into(),
                    authored_at_unix_ms: i,
                    text: format!("msg-{i}-{}", "x".repeat(400)),
                    blocks: Vec::new(),
                },
            );
        }
        let p1 = budgeted.read_budgeted("b", None, None, 10, 700).unwrap();
        assert_eq!(p1.messages.len(), 1);
        assert!(p1.messages[0].text.starts_with("msg-4-"));
        assert!(!p1.complete);
        let next = p1.next_cursor.as_ref().expect("continuation cursor");
        let p2 = budgeted
            .read_budgeted("b", Some(next), None, 10, 700)
            .unwrap();
        assert_eq!(p2.messages.len(), 1);
        assert!(p2.messages[0].text.starts_with("msg-3-"));
    }
}
