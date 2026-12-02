//! Recover a lost Cloud Host broker credential.
//!
//! Usage: `cloud_recover <api-origin> <host-id> <state-dir>`

use whalerein_hub::cloud::{CloudEnrollment, CloudEnrollmentConfig};
use whalerein_hub::transport::crypto::HostIdentity;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 3 {
        return Err("usage: cloud_recover <api-origin> <host-id> <state-dir>".into());
    }
    let state = std::path::PathBuf::from(&args[2]);
    let key = std::fs::read_to_string(state.join("host-noise-key"))?;
    let key: [u8; 32] = hex::decode(key.trim())?.try_into().map_err(|_| "bad key")?;
    let identity = HostIdentity::from_private(key)?;
    let client = CloudEnrollment::new(
        CloudEnrollmentConfig {
            api_origin: args[0].clone(),
            issuer: std::env::var("WHALEREIN_CLOUD_ISSUER").unwrap_or_else(|_| args[0].clone()),
            host_id: args[1].clone(),
            display_name: "WhaleRein Hub".into(),
            locale: "en".into(),
            service: "official-local".into(),
            environment: "local".into(),
            allow_loopback: true,
            ca_pem: std::env::var_os("WHALEREIN_CLOUD_CA")
                .and_then(|path| std::fs::read(path).ok()),
        },
        identity,
    )?;
    let intent = client.create_recovery_intent().await?;
    println!(
        "{}",
        serde_json::json!({
            "intent_id": intent.intent_id,
            "approval_url": intent.approval_url,
        })
    );
    let recovered = client.poll_recovery(&intent).await?;
    let credential = client.replace_credential(&recovered).await?;
    let path = state.join("cloud-credential.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&credential)?)?;
    println!("recovered {}", credential.authority());
    Ok(())
}
