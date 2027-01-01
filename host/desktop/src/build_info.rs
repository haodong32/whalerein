//! Compile-time build-channel metadata for WhaleRein Hub.
//!
//! Mirrors the iOS three-channel contract (`dev` / `preview` / `prod`):
//! - `preview` (Cargo feature `preview`): release-optimized preview build with
//!   its own bundle identifier (`com.whalerein.hub.preview`), Keychain service,
//!   display name (`WhaleRein Hub Preview`), lime preview icon, and Cloud
//!   environment selector.
//! - `dev` (`debug_assertions` without `preview`): local developer build.
//! - `prod` (release without `preview`): fail-closed production build locked to
//!   the Production Cloud environment.

/// Build-channel axis for WhaleRein Hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildChannel {
    Dev,
    Preview,
    Prod,
}

impl BuildChannel {
    /// Active build channel compiled into this binary.
    pub const fn current() -> Self {
        if cfg!(feature = "preview") {
            Self::Preview
        } else if cfg!(debug_assertions) {
            Self::Dev
        } else {
            Self::Prod
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Preview => "preview",
            Self::Prod => "prod",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Preview => "WhaleRein Hub Preview",
            Self::Dev | Self::Prod => "WhaleRein Hub",
        }
    }

    /// OS credential store service name; Preview uses an isolated namespace so
    /// signing in or out never interferes with the production Hub installation.
    pub const fn keyring_service(self) -> &'static str {
        match self {
            Self::Preview => "com.whalerein.hub.preview",
            Self::Dev | Self::Prod => "com.whalerein.hub",
        }
    }

    pub const fn quit_menu_label(self) -> &'static str {
        match self {
            Self::Preview => "Quit WhaleRein Hub Preview",
            Self::Dev | Self::Prod => "Quit WhaleRein Hub",
        }
    }

    pub const fn quit_dialog_title(self) -> &'static str {
        match self {
            Self::Preview => "Quit WhaleRein Hub Preview?",
            Self::Dev | Self::Prod => "Quit WhaleRein Hub?",
        }
    }

    pub const fn environment_menu_label(self) -> &'static str {
        match self {
            Self::Preview => "PREVIEW · Cloud environment",
            Self::Dev | Self::Prod => "DEBUG · Cloud environment",
        }
    }

    pub const fn allows_environment_selection_by_default(self) -> bool {
        matches!(self, Self::Dev | Self::Preview)
    }

    /// OS login-item app name for this channel.
    ///
    /// Dev builds deliberately have no autostart registration: they share the
    /// production product name and identity, and a debug binary launched at
    /// login would run without the isolated `WHALEREIN_HUB_STATE_DIR` against
    /// the installed Hub's state. Preview and Prod keep explicit, distinct
    /// names so a login item only ever replaces its own channel's entry.
    pub const fn autostart_app_name(self) -> Option<&'static str> {
        match self {
            Self::Dev => None,
            Self::Preview => Some("WhaleRein Hub Preview"),
            Self::Prod => Some("WhaleRein Hub"),
        }
    }
}

pub const fn channel() -> BuildChannel {
    BuildChannel::current()
}

pub const fn display_name() -> &'static str {
    channel().display_name()
}

pub const fn keyring_service() -> &'static str {
    channel().keyring_service()
}

pub const fn quit_menu_label() -> &'static str {
    channel().quit_menu_label()
}

pub const fn quit_dialog_title() -> &'static str {
    channel().quit_dialog_title()
}

pub const fn environment_menu_label() -> &'static str {
    channel().environment_menu_label()
}

pub const fn autostart_app_name() -> Option<&'static str> {
    channel().autostart_app_name()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_channel_isolates_display_name_keyring_and_env_selector() {
        assert_eq!(BuildChannel::Preview.as_str(), "preview");
        assert_eq!(
            BuildChannel::Preview.display_name(),
            "WhaleRein Hub Preview"
        );
        assert_eq!(
            BuildChannel::Preview.keyring_service(),
            "com.whalerein.hub.preview"
        );
        assert_eq!(
            BuildChannel::Preview.quit_menu_label(),
            "Quit WhaleRein Hub Preview"
        );
        assert_eq!(
            BuildChannel::Preview.quit_dialog_title(),
            "Quit WhaleRein Hub Preview?"
        );
        assert_eq!(
            BuildChannel::Preview.environment_menu_label(),
            "PREVIEW · Cloud environment"
        );
        assert!(BuildChannel::Preview.allows_environment_selection_by_default());
    }

    #[test]
    fn prod_channel_fails_closed_on_environment_selection() {
        assert_eq!(BuildChannel::Prod.as_str(), "prod");
        assert_eq!(BuildChannel::Prod.display_name(), "WhaleRein Hub");
        assert_eq!(BuildChannel::Prod.keyring_service(), "com.whalerein.hub");
        assert_eq!(BuildChannel::Prod.quit_menu_label(), "Quit WhaleRein Hub");
        assert_eq!(
            BuildChannel::Prod.quit_dialog_title(),
            "Quit WhaleRein Hub?"
        );
        assert_eq!(
            BuildChannel::Prod.environment_menu_label(),
            "DEBUG · Cloud environment"
        );
        assert!(!BuildChannel::Prod.allows_environment_selection_by_default());
    }

    #[test]
    fn dev_channel_enables_environment_selection_with_standard_identity() {
        assert_eq!(BuildChannel::Dev.as_str(), "dev");
        assert_eq!(BuildChannel::Dev.display_name(), "WhaleRein Hub");
        assert_eq!(BuildChannel::Dev.keyring_service(), "com.whalerein.hub");
        assert!(BuildChannel::Dev.allows_environment_selection_by_default());
    }

    #[test]
    fn autostart_labels_keep_prod_and_preview_isolated_and_disable_dev() {
        assert_eq!(
            BuildChannel::Dev.autostart_app_name(),
            None,
            "dev must never register a login item against prod identity"
        );
        assert_eq!(
            BuildChannel::Prod.autostart_app_name(),
            Some(BuildChannel::Prod.display_name())
        );
        assert_eq!(
            BuildChannel::Preview.autostart_app_name(),
            Some(BuildChannel::Preview.display_name())
        );
        assert_ne!(
            BuildChannel::Prod.autostart_app_name(),
            BuildChannel::Preview.autostart_app_name()
        );
    }

    #[test]
    fn current_channel_matches_compile_time_configuration() {
        #[cfg(feature = "preview")]
        assert_eq!(channel(), BuildChannel::Preview);
        #[cfg(all(not(feature = "preview"), debug_assertions))]
        assert_eq!(channel(), BuildChannel::Dev);
        #[cfg(all(not(feature = "preview"), not(debug_assertions)))]
        assert_eq!(channel(), BuildChannel::Prod);
    }
}
