use std::fs;

fn main() {
    let path = "../../../host/plugins/dsh-app-server/package.json";
    println!("cargo:rerun-if-changed={path}");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(path).expect("read the DSH App Server manifest"))
            .expect("parse the DSH App Server manifest");
    assert_eq!(manifest["name"], "@whalerein/dsh-app-server");
    assert_eq!(manifest["dshAppServerProtocol"], 1);
    let version = manifest["version"].as_str().expect("App Server version");
    assert!(version
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c)));
    println!("cargo:rustc-env=WHALEREIN_DSH_APP_SERVER_VERSION={version}");
}
