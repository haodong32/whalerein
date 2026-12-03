use std::path::{Path, PathBuf};

use whalerein_core::api::{ClientConfig, ClientService, Environment};
use whalerein_core::{Core, CoreError};

use crate::cli::{Command, LoginEnvironment};

pub(crate) struct Configuration {
    pub path: PathBuf,
    selected: Option<(PathBuf, String)>,
    pub managed: bool,
}

impl Configuration {
    pub fn resolve(
        config: Option<PathBuf>,
        mut profile: Option<String>,
        command: &Command,
    ) -> Result<Self, CoreError> {
        if let Command::UseProfile { name } = command {
            if config.is_some() || profile.is_some() {
                return Err(CoreError::InvalidInput(
                    "Specify the profile name only once.".into(),
                ));
            }
            profile = Some(name.clone());
        }
        let environment = match command {
            Command::Login { environment } => *environment,
            _ => None,
        };
        if let Some(path) = config {
            if environment.is_some() {
                return Err(CoreError::InvalidInput(
                    "Choose --environment for a managed profile, or select an existing --config."
                        .into(),
                ));
            }
            return Ok(Self {
                path,
                selected: None,
                managed: false,
            });
        }

        let root = profile_root()?;
        let selection_path = root.join("active-profile");
        let unmanaged = root.join("config.toml");
        let explicit = profile.is_some() || environment.is_some();
        let name = match (profile, environment) {
            (Some(name), _) => name,
            (None, Some(environment)) => match environment {
                LoginEnvironment::Production => "production",
                LoginEnvironment::Staging => "staging",
                LoginEnvironment::Local => "local",
            }
            .into(),
            (None, None) => match std::fs::read_to_string(&selection_path) {
                Ok(name) => name.trim().to_owned(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if configuration_exists(&unmanaged)? {
                        return Ok(Self {
                            path: unmanaged,
                            selected: None,
                            managed: false,
                        });
                    }
                    "production".into()
                }
                Err(error) => {
                    return Err(CoreError::Config(format!(
                        "Could not read the active profile: {error}"
                    )))
                }
            },
        };
        if !valid_name(&name) {
            return Err(CoreError::InvalidInput(
                "Profile names use 1–64 lowercase letters, digits, or hyphens and start with a letter or digit.".into(),
            ));
        }
        let path = root.join("profiles").join(&name).join("config.toml");
        if matches!(command, Command::Login { .. }) && !configuration_exists(&path)? {
            let mut config = ClientConfig::new(ClientService::WhaleReinCloud, "./state");
            config.cloud_environment =
                Some(environment.unwrap_or(LoginEnvironment::Production).into());
            Core::create_config(&path, &config)?;
        }
        let selected = (explicit || matches!(command, Command::Login { .. }))
            .then_some((selection_path, name));
        Ok(Self {
            path,
            selected,
            managed: true,
        })
    }

    pub fn activate(&self) -> Result<(), CoreError> {
        if let Some((path, name)) = &self.selected {
            Core::write_config_atomically(path, name.as_bytes())?;
        }
        Ok(())
    }

    pub fn validate_environment(&self, core: &Core, command: &Command) -> Result<(), CoreError> {
        if let Command::Login {
            environment: Some(environment),
        } = command
        {
            let config = core.client_config();
            if config.service != ClientService::WhaleReinCloud
                || config.cloud_environment.unwrap_or(Environment::Production)
                    != (*environment).into()
            {
                return Err(CoreError::InvalidInput(
                    "This profile already uses a different environment. Choose a new name with --profile NAME.".into(),
                ));
            }
        }
        Ok(())
    }
}

fn profile_root() -> Result<PathBuf, CoreError> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(path).join(".whalerein"))
        .ok_or_else(|| {
            CoreError::Config("cannot resolve the home directory; pass --config FILE".into())
        })
}

fn valid_name(name: &str) -> bool {
    fn alphanumeric(byte: u8) -> bool {
        byte.is_ascii_lowercase() || byte.is_ascii_digit()
    }
    name.len() <= 64
        && name.bytes().next().is_some_and(alphanumeric)
        && name.bytes().all(|byte| alphanumeric(byte) || byte == b'-')
}

pub(crate) fn configuration_exists(path: &Path) -> Result<bool, CoreError> {
    path.try_exists()
        .map_err(|error| CoreError::Config(format!("Could not inspect the configuration: {error}")))
}
