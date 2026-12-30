//! Validate the bundled OpenCode plugin manifest and export its version.
//!
//! The plugin is distributed as a single self-contained `.mjs` file inside the
//! Hub bundle; its package manifest stays the source of truth for the version
//! stamped into the file's first-line metadata marker.

use std::fs;

fn main() {
    let path = "../../../host/plugins/opencode-app-server/package.json";
    println!("cargo:rerun-if-changed={path}");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(path).expect("read the OpenCode App Server plugin manifest"),
    )
    .expect("parse the OpenCode App Server plugin manifest");
    assert_eq!(manifest["name"], "@whalerein/opencode-app-server");
    let version = manifest["version"]
        .as_str()
        .expect("OpenCode App Server plugin version");
    assert!(version
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c)));
    println!("cargo:rustc-env=WHALEREIN_OPENCODE_APP_SERVER_VERSION={version}");
}
