//! Round-trips a secret through the real OS key store.
use nexus_core::keystore::{KeyStore, load_identity};
fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join("nexus-keychain-probe");
    std::fs::create_dir_all(&dir)?;
    let ks = KeyStore::open(&dir);
    println!("backend: {}", ks.backend_name());
    let (a, created) = load_identity(&ks, &dir)?;
    println!("identity {} created={created}", a.fingerprint());
    let (b, created) = load_identity(&ks, &dir)?;
    println!("identity {} created={created}", b.fingerprint());
    assert_eq!(a.public(), b.public());
    ks.delete("device.key")?;
    assert!(ks.get("device.key")?.is_none());
    println!("OK: stored, read back, deleted");
    Ok(())
}
