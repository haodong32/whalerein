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

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ProfileEntry {
    pub name: String,
    pub active: bool,
    pub service: Option<String>,
    pub environment: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ProfileInventory {
    pub active: Option<String>,
    pub profiles: Vec<ProfileEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_config: Option<String>,
}

pub(crate) fn list_profiles(
    config: Option<&Path>,
    profile: Option<&str>,
) -> Result<ProfileInventory, CoreError> {
    if config.is_some() || profile.is_some() {
        return Err(CoreError::InvalidInput(
            "Do not combine `profile list` with --config or --profile.".into(),
        ));
    }
    let root = profile_root()?;
    list_profiles_in(&root)
}

pub(crate) fn list_profiles_in(root: &Path) -> Result<ProfileInventory, CoreError> {
    let selection_path = root.join("active-profile");
    let selected = match std::fs::read_to_string(&selection_path) {
        Ok(name) => {
            let trimmed = name.trim().to_owned();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(CoreError::Config(format!(
                "Could not read the active profile: {error}"
            )));
        }
    };

    let unmanaged = root.join("config.toml");
    let legacy_config = if selected.is_none() && configuration_exists(&unmanaged)? {
        Some(unmanaged.display().to_string())
    } else {
        None
    };

    let profiles_dir = root.join("profiles");
    let mut entries = Vec::new();
    match std::fs::read_dir(&profiles_dir) {
        Ok(dir) => {
            for item in dir {
                let item = item.map_err(|error| {
                    CoreError::Config(format!("Could not read profiles directory: {error}"))
                })?;
                let Ok(file_type) = item.file_type() else {
                    continue;
                };
                if !file_type.is_dir() {
                    continue;
                }
                let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !valid_name(&name) {
                    continue;
                }
                let config_path = item.path().join("config.toml");
                if !configuration_exists(&config_path)? {
                    continue;
                }
                let (service, environment) = read_profile_metadata(&config_path);
                let active = selected.as_deref() == Some(name.as_str())
                    || (selected.is_none() && legacy_config.is_none() && name == "production");
                entries.push(ProfileEntry {
                    name,
                    active,
                    service,
                    environment,
                    path: config_path.display().to_string(),
                });
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CoreError::Config(format!(
                "Could not read profiles directory: {error}"
            )));
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    let active = entries
        .iter()
        .find(|entry| entry.active)
        .map(|entry| entry.name.clone())
        .or(selected);
    Ok(ProfileInventory {
        active,
        profiles: entries,
        legacy_config,
    })
}

fn read_profile_metadata(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (None, None);
    };
    let mut service = None;
    let mut environment = None;
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            break;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"').trim_matches('\'').trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "service" => service = Some(value.to_owned()),
            "cloud_environment" => environment = Some(value.to_owned()),
            _ => {}
        }
    }
    if service.as_deref() == Some("whalerein_cloud") && environment.is_none() {
        environment = Some("production".to_owned());
    }
    (service, environment)
}

pub(crate) fn render_profiles(inventory: &ProfileInventory) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if let Some(legacy) = &inventory.legacy_config {
        let _ = writeln!(out, "* legacy config ({legacy})");
    }
    if inventory.profiles.is_empty() {
        if inventory.legacy_config.is_none() {
            out.push_str("No managed profiles found. Run `whalerein login` to create one.\n");
        }
        return out;
    }
    for entry in &inventory.profiles {
        let marker = if entry.active { "*" } else { " " };
        let summary = match (&entry.service, &entry.environment) {
            (Some(service), Some(env)) => format!("{service} / {env}"),
            (Some(service), None) => service.clone(),
            _ => "unreadable config".to_owned(),
        };
        let _ = writeln!(out, "{marker} {} ({summary})", entry.name);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_profiles_in_reports_active_sorted_and_legacy_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty = list_profiles_in(dir.path()).expect("empty");
        assert!(empty.profiles.is_empty());
        assert_eq!(empty.active, None);
        assert_eq!(empty.legacy_config, None);
        assert!(render_profiles(&empty).contains("No managed profiles found"));

        // Legacy unmanaged config.toml is reported when no active-profile file exists.
        std::fs::write(
            dir.path().join("config.toml"),
            "version = 1\nservice = \"standalone\"\ndata_dir = \"./state\"\n",
        )
        .unwrap();
        let legacy = list_profiles_in(dir.path()).expect("legacy");
        assert!(legacy.legacy_config.is_some());
        assert!(render_profiles(&legacy).contains("* legacy config"));

        // Managed profiles generated through Core::create_config sort by name
        // and honor active-profile, ensuring our reader matches Core's schema.
        let staging_dir = dir.path().join("profiles").join("staging");
        let prod_dir = dir.path().join("profiles").join("production");
        let standalone_dir = dir.path().join("profiles").join("home-lan");
        std::fs::create_dir_all(&staging_dir).unwrap();
        std::fs::create_dir_all(&prod_dir).unwrap();
        std::fs::create_dir_all(&standalone_dir).unwrap();
        let mut staging_cfg = ClientConfig::new(ClientService::WhaleReinCloud, "./state");
        staging_cfg.cloud_environment = Some(Environment::Staging);
        Core::create_config(&staging_dir.join("config.toml"), &staging_cfg).unwrap();
        let prod_cfg = ClientConfig::new(ClientService::WhaleReinCloud, "./state");
        Core::create_config(&prod_dir.join("config.toml"), &prod_cfg).unwrap();
        let standalone_cfg = ClientConfig::new(ClientService::Standalone, "./state");
        Core::create_config(&standalone_dir.join("config.toml"), &standalone_cfg).unwrap();
        std::fs::write(dir.path().join("active-profile"), "staging\n").unwrap();

        let listed = list_profiles_in(dir.path()).expect("listed");
        assert_eq!(listed.active.as_deref(), Some("staging"));
        assert_eq!(listed.legacy_config, None);
        let names: Vec<&str> = listed.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["home-lan", "production", "staging"]);
        assert_eq!(
            listed.profiles[1].environment.as_deref(),
            Some("production")
        );
        assert!(listed.profiles[2].active);
        assert!(!listed.profiles[1].active);
        let human = render_profiles(&listed);
        assert!(human.contains("* staging (whalerein_cloud / staging)"));
        assert!(human.contains("  production (whalerein_cloud / production)"));
        assert!(human.contains("  home-lan (standalone)"));
    }

    #[test]
    fn list_profiles_rejects_config_or_profile_override() {
        assert!(list_profiles(Some(Path::new("/tmp/a.toml")), None).is_err());
        assert!(list_profiles(None, Some("staging")).is_err());
    }
}
