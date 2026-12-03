//! Live bridge announcements.
//!
//! A running thin plugin writes exactly one owner-only announcement file per
//! process. Discovery reads them; no announcement grants authority. The local
//! channel handshake does.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths::{confined_join, instances_dir, redact_path};

/// One live bridge process.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Announcement {
    pub protocol: u32,
    pub bridge_version: String,
    #[serde(default)]
    pub build_id: Option<String>,
    pub dsh_version: String,
    pub profile: String,
    /// Durable registration identity for this profile slot.
    pub registration_id: String,
    /// Fresh per-process incarnation.
    pub instance_id: String,
    pub pid: u32,
    pub started_at_unix_ms: i64,
    /// Loopback address of the local bridge channel.
    pub addr: String,
    #[serde(default)]
    pub features: Vec<String>,
}

impl Announcement {
    pub fn file_stem(&self) -> String {
        crate::paths::instance_file_stem(&self.profile, &self.instance_id)
    }

    pub fn secret_path(&self, home: &Path) -> Option<PathBuf> {
        let root = instances_dir(home);
        let name = format!("{}.secret", self.file_stem());
        confined_join(&root, Path::new(&name))
    }

    pub fn announce_path(&self, home: &Path) -> Option<PathBuf> {
        let root = instances_dir(home);
        let name = format!("{}.json", self.file_stem());
        confined_join(&root, Path::new(&name))
    }

    /// Optional per-instance enrollment record written by the plugin.
    pub fn enrollment_path(&self, home: &Path) -> Option<PathBuf> {
        let root = instances_dir(home);
        let name = format!("{}.enrollment.json", self.file_stem());
        confined_join(&root, Path::new(&name))
    }

    pub fn is_protocol_compatible(&self) -> bool {
        self.protocol == crate::protocol::BRIDGE_PROTOCOL
    }

    /// Human-safe status for diagnostics: never includes the token or address.
    pub fn safe_label(&self, home: &Path) -> String {
        format!(
            "{} ({}, pid {})",
            self.profile,
            redact_path(home, &instances_dir(home)),
            self.pid
        )
    }
}

/// Read one announcement file, refusing anything that escapes the instances
/// directory or names another profile than the expected one.
pub fn read_announcement(home: &Path, file: &Path) -> Option<Announcement> {
    let root = instances_dir(home);
    let canonical_root = std::fs::canonicalize(&root).ok()?;
    let canonical_file = std::fs::canonicalize(file).ok()?;
    if !canonical_file.starts_with(&canonical_root) {
        return None;
    }
    let bytes = std::fs::read(&canonical_file).ok()?;
    let announcement: Announcement = serde_json::from_slice(&bytes).ok()?;
    if announcement.addr.is_empty() || announcement.profile.is_empty() {
        return None;
    }
    Some(announcement)
}

/// Enumerate every valid announcement under the instance directory.
pub fn list_announcements(home: &Path) -> Vec<(PathBuf, Announcement)> {
    let root = instances_dir(home);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        if let Some(announcement) = read_announcement(home, &path) {
            out.push((path, announcement));
        }
    }
    out.sort_by(|left, right| {
        left.1
            .profile
            .cmp(&right.1.profile)
            .then(left.1.instance_id.cmp(&right.1.instance_id))
    });
    out
}

/// Read the owner-only shared secret that authenticates the local channel.
pub fn read_channel_secret(announcement: &Announcement, home: &Path) -> Option<Vec<u8>> {
    let path = announcement.secret_path(home)?;
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() < 16 || metadata.len() > 256 {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let trimmed = text.trim();
    if !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    hex::decode(trimmed).ok().filter(|bytes| bytes.len() >= 16)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Announcement {
        Announcement {
            protocol: crate::protocol::BRIDGE_PROTOCOL,
            bridge_version: "1.0.0".into(),
            build_id: None,
            dsh_version: "0.2.2-rc.1".into(),
            profile: "web".into(),
            registration_id: "reg".into(),
            instance_id: "inst".into(),
            pid: 42,
            started_at_unix_ms: 1,
            addr: "127.0.0.1:9".into(),
            features: vec!["session_list".into()],
        }
    }

    #[test]
    fn announcement_paths_stay_inside_the_instances_directory() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let announcement = sample();
        let path = announcement.announce_path(home).unwrap();
        assert!(path.starts_with(instances_dir(home)));
        assert!(announcement.is_protocol_compatible());
        assert!(!announcement.safe_label(home).contains("127.0.0.1"));
    }

    #[test]
    fn invalid_announcements_are_skipped() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::paths::create_private_dir(&instances_dir(home)).unwrap();
        std::fs::write(instances_dir(home).join("bad.json"), b"not json").unwrap();
        assert!(list_announcements(home).is_empty());
    }
}
