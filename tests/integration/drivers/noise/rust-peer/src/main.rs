//! Rust verifier for the deterministic WhaleRein v1 protocol fixture.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).ok_or("PQ v1 fixture path is required")?;
    let fixture = std::fs::read_to_string(path)?;
    if !whalerein_crypto::verify_v3_vectors(&fixture)? {
        return Err("PQ v1 fixture did not match".into());
    }
    println!(r#"{{"ok":true,"peer":"rust","description":"PQ v1 fixture matches"}}"#);
    Ok(())
}
