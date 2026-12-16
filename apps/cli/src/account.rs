use serde_json::json;
use whalerein_core::api::{
    AccountState, ClientService, ClientStatus, Core, CoreResult, DeviceAccess,
};

use crate::cli::Command;
use crate::output::{account_hosts_data, render_account_hosts, CliOutcome};

fn render_account_status(status: &ClientStatus) -> String {
    let label = match status.service {
        ClientService::WhaleReinCloud => "WhaleRein Cloud",
        ClientService::Standalone => "Standalone",
    };
    let account_state = match status.account_state {
        AccountState::NotApplicable => "not applicable",
        AccountState::SignedIn => "signed in",
        AccountState::SignedOut if status.remote_signout_pending => {
            "signed out (remote sign-out pending)"
        }
        AccountState::SignedOut => "signed out",
    };
    let device_access = match status.device_access {
        DeviceAccess::Unpaired => "unpaired",
        DeviceAccess::Ready => "ready",
        DeviceAccess::RevocationPending => "revocation pending",
        DeviceAccess::Revoked => "revoked",
        DeviceAccess::Unavailable => "unavailable",
        DeviceAccess::SignInRequired => "sign in to access Hosts",
    };
    let environment_suffix = status
        .testing_environment
        .map_or_else(String::new, |value| format!(" ({value}, testing)"));
    let signout_notice = if status.remote_signout_pending
        && matches!(status.account_state, AccountState::SignedIn)
    {
        "\nPrevious remote sign-out is pending."
    } else {
        ""
    };
    let config = crate::output::sanitize_field(&status.config.display().to_string());
    let data_dir = crate::output::sanitize_field(&status.data_dir.display().to_string());
    let default_host =
        crate::output::sanitize_field(status.default_host.as_deref().unwrap_or("none"));
    format!(
        "Configuration: {}\nData directory: {}\nService: {label}{environment_suffix}\nAccount: {account_state}\nDevice access: {device_access}\nDefault Host: {}{signout_notice}",
        config,
        data_dir,
        default_host,
    )
}

pub(crate) async fn run(core: &Core, command: &Command) -> CoreResult<CliOutcome> {
    Ok(match command {
        Command::Login { .. } => {
            let account = core
                .login(|prompt| {
                    eprintln!("Open {} in your browser.", prompt.verification_uri);
                    eprintln!("Enter the code shown here: {}", prompt.user_code);
                })
                .await?;
            CliOutcome::success(
                command,
                json!({"account": account.account, "workspace": account.workspace}),
                "Signed in. Run `whalerein host list` to find a Host.",
            )
        }
        Command::AccountStatus => {
            let status = core.status().await?;
            let human = render_account_status(&status);
            let data = json!(status);
            CliOutcome::success(command, data, human)
        }
        Command::Hosts => {
            let hosts = core.account_hosts().await?;
            CliOutcome::success(
                command,
                account_hosts_data(&hosts),
                render_account_hosts(&hosts),
            )
        }
        Command::AccountSessions => {
            let sessions = core.cloud_account_sessions().await?;
            let current = core.current_cloud_session_id()?;
            let human = if sessions.is_empty() {
                "No Cloud sessions.".into()
            } else {
                let mut rows =
                    vec!["SESSION ID\tSTATUS\tEXPIRES\tCURRENT\tINSTALLATION ID".to_owned()];
                rows.extend(sessions.iter().map(|session| {
                    let expires_ms =
                        i64::try_from(session.expires_at.saturating_mul(1000)).unwrap_or(i64::MAX);
                    format!(
                        "{}\t{}\t{}\t{}\t{}",
                        crate::output::sanitize_field(&session.session_id),
                        session.state.as_str(),
                        crate::output::relative_time(expires_ms),
                        if current.as_ref() == Some(&session.session_id) {
                            "this CLI"
                        } else {
                            "–"
                        },
                        crate::output::sanitize_field(&session.instance_id),
                    )
                }));
                rows.join("\n")
            };
            CliOutcome::success(
                command,
                json!({"sessions": sessions, "current_session_id": current}),
                human,
            )
        }
        Command::AccountRevokeAllSessions => {
            let state = core.revoke_all_cloud_account_sessions().await?;
            let human = if state == whalerein_core::api::AccountSessionState::Revoked {
                "All Cloud sessions signed out."
            } else {
                "Signed out on this device. To confirm sign-out for all apps, check App sign-ins in the console."
            };
            CliOutcome::success(command, json!({"state": state}), human)
        }
        Command::AccountRevokeSession { id } => {
            let state = core.revoke_cloud_account_session(id).await?;
            let human = if state == whalerein_core::api::AccountSessionState::Revoked {
                "Cloud session signed out."
            } else {
                "Remote sign-out is pending."
            };
            CliOutcome::success(command, json!({"session_id": id, "state": state}), human)
        }
        Command::Logout => {
            let complete = core.logout().await?;
            let message = if complete {
                "Signed out."
            } else {
                "Signed out on this device. Remote sign-out is pending."
            };
            CliOutcome::success(
                command,
                json!({"signed_out": true, "remote_signout_pending": !complete}),
                message,
            )
        }
        _ => unreachable!("only account commands are dispatched here"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn account_status_sanitizes_paths_and_default_host() {
        let status = ClientStatus {
            config: PathBuf::from("fixture-\u{1b}[31mconfig"),
            data_dir: PathBuf::from("fixture-\u{1b}[31mdata"),
            service: ClientService::WhaleReinCloud,
            testing_environment: None,
            instance_id: None,
            account_state: AccountState::SignedOut,
            remote_signout_pending: false,
            default_host: Some("host-\u{1b}[31mname".into()),
            device_access: DeviceAccess::Unpaired,
        };
        let human = render_account_status(&status);
        assert!(!human.contains('\u{1b}'), "{human}");
        assert!(human.contains("Configuration: fixture-config"), "{human}");
        assert!(human.contains("Default Host: host-name"), "{human}");
    }

    #[test]
    fn account_status_labels_every_account_and_device_state() {
        fn status(
            service: ClientService,
            account_state: AccountState,
            remote_signout_pending: bool,
            device_access: DeviceAccess,
        ) -> ClientStatus {
            ClientStatus {
                config: PathBuf::from("/config.toml"),
                data_dir: PathBuf::from("/state"),
                service,
                testing_environment: None,
                instance_id: None,
                account_state,
                remote_signout_pending,
                default_host: None,
                device_access,
            }
        }

        let signed_in = render_account_status(&status(
            ClientService::WhaleReinCloud,
            AccountState::SignedIn,
            false,
            DeviceAccess::Ready,
        ));
        assert!(signed_in.contains("Account: signed in"), "{signed_in}");
        assert!(
            !signed_in.contains("remote sign-out pending"),
            "{signed_in}"
        );

        // A retained remote sign-out is reported next to both states instead of
        // being collapsed into plain signed-in/signed-out.
        let pending_signed_in = render_account_status(&status(
            ClientService::WhaleReinCloud,
            AccountState::SignedIn,
            true,
            DeviceAccess::Ready,
        ));
        assert!(pending_signed_in.contains("Account: signed in"));
        assert!(pending_signed_in.contains("Previous remote sign-out is pending."));

        let pending_signed_out = render_account_status(&status(
            ClientService::WhaleReinCloud,
            AccountState::SignedOut,
            true,
            DeviceAccess::RevocationPending,
        ));
        assert!(
            pending_signed_out.contains("Account: signed out (remote sign-out pending)"),
            "{pending_signed_out}"
        );
        assert!(pending_signed_out.contains("Device access: revocation pending"));
        assert!(!pending_signed_out.contains("Previous remote sign-out is pending."));

        for (device_access, label) in [
            (DeviceAccess::Unpaired, "unpaired"),
            (DeviceAccess::Ready, "ready"),
            (DeviceAccess::RevocationPending, "revocation pending"),
            (DeviceAccess::Revoked, "revoked"),
            (DeviceAccess::Unavailable, "unavailable"),
            (DeviceAccess::SignInRequired, "sign in to access Hosts"),
        ] {
            let human = render_account_status(&status(
                ClientService::WhaleReinCloud,
                AccountState::NotApplicable,
                false,
                device_access,
            ));
            assert!(human.contains("Account: not applicable"), "{human}");
            assert!(
                human.contains(&format!("Device access: {label}")),
                "{human}"
            );
        }

        let standalone = render_account_status(&status(
            ClientService::Standalone,
            AccountState::NotApplicable,
            false,
            DeviceAccess::Unpaired,
        ));
        assert!(standalone.contains("Service: Standalone"), "{standalone}");
        assert!(standalone.contains("Default Host: none"), "{standalone}");
    }

    #[test]
    fn account_status_marks_a_testing_environment() {
        let status = ClientStatus {
            config: PathBuf::from("/config.toml"),
            data_dir: PathBuf::from("/state"),
            service: ClientService::WhaleReinCloud,
            testing_environment: Some("staging".into()),
            instance_id: None,
            account_state: AccountState::SignedOut,
            remote_signout_pending: false,
            default_host: None,
            device_access: DeviceAccess::SignInRequired,
        };
        let human = render_account_status(&status);
        assert!(
            human.contains("Service: WhaleRein Cloud (staging, testing)"),
            "{human}"
        );
        assert!(human.contains("Account: signed out"), "{human}");
    }
}
