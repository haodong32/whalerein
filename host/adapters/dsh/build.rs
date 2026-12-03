use std::{env, fs, path::PathBuf};

fn main() {
    let path = "plugin/package.json";
    println!("cargo:rerun-if-changed={path}");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(path).expect("read the bundled DSH bridge manifest"))
            .expect("parse the bundled DSH bridge manifest");
    let version = manifest["version"].as_str().expect("bridge version");
    assert!(version
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c)));
    println!("cargo:rustc-env=WHALEREIN_DSH_BRIDGE_VERSION={version}");
    let protocol = manifest["whalereinBridgeProtocol"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .expect("bridge protocol number");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    fs::write(
        out.join("bridge_protocol.rs"),
        format!("pub const BRIDGE_PROTOCOL: u32 = {protocol};\n"),
    )
    .expect("write bridge protocol constant");
}
