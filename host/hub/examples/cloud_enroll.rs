//! Enroll this Host with a Cloud service and write the broker credential.
//!
//! Usage:
//! `cargo run -p whalerein-hub --example cloud_enroll -- <api-origin> <host-id> <service> <environment> <state-dir>`

use whalerein_hub::cloud::{BrokerCredential, CloudEnrollment, CloudEnrollmentConfig};
use whalerein_hub::transport::crypto::HostIdentity;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 5 {
        return Err(
            "usage: cloud_enroll <api-origin> <host-id> <service> <environment> <state-dir>".into(),
        );
    }
    let state = std::path::PathBuf::from(&args[4]);
    std::fs::create_dir_all(&state)?;
    let key_path = state.join("host-noise-key");
    let identity = match std::fs::read_to_string(&key_path) {
        Ok(text) => {
            let bytes = hex::decode(text.trim())?;
            let key: [u8; 32] = bytes.try_into().map_err(|_| "bad key length")?;
            HostIdentity::from_private(key)?
        }
        Err(_) => {
            let identity = HostIdentity::generate();
            std::fs::write(
                &key_path,
                format!("{}\n", hex::encode(identity.private_key())),
            )?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
            }
            identity
        }
    };
    let client = CloudEnrollment::new(
        CloudEnrollmentConfig {
            api_origin: args[0].clone(),
            issuer: std::env::var("WHALEREIN_CLOUD_ISSUER").unwrap_or_else(|_| args[0].clone()),
            host_id: args[1].clone(),
            display_name: "WhaleRein Hub".into(),
            locale: "en".into(),
            service: args[2].clone(),
            environment: args[3].clone(),
            allow_loopback: true,
            ca_pem: std::env::var_os("WHALEREIN_CLOUD_CA")
                .and_then(|path| std::fs::read(path).ok()),
        },
        identity,
    )?;
    let intent = client.create_intent().await?;
    println!(
        "{}",
        serde_json::json!({
            "request_id": intent.id,
            "approve_url": intent.approve_url,
            "fingerprint": intent.fingerprint,
        })
    );
    let approved = client.poll(&intent).await?;
    let credential: BrokerCredential = client.enroll(&approved).await?;
    let path = state.join("cloud-credential.json");
    let text = serde_json::to_vec_pretty(&credential)?;
    std::fs::write(&path, &text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    println!("enrolled {}", credential.authority());
    Ok(())
}
