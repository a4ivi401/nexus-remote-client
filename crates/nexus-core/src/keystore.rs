//! Secret storage: the device key and the OPAQUE password record.
//!
//! Default backend is the OS key store (macOS Keychain, Windows Credential
//! Manager, Secret Service on Linux). If it is unavailable — or
//! `NEXUS_KEYSTORE=file` is set, e.g. for unsigned development builds that
//! would otherwise trigger a Keychain prompt on every rebuild — secrets go
//! to owner-only files in the data directory.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const SERVICE: &str = "org.nexus.remote";

pub enum KeyStore {
    Os { account_suffix: String },
    File { dir: PathBuf },
}

impl KeyStore {
    /// Pick a backend for the data directory `dir`.
    pub fn open(dir: &Path) -> Self {
        let forced_file =
            std::env::var("NEXUS_KEYSTORE").is_ok_and(|v| v.eq_ignore_ascii_case("file"));
        if !forced_file && keyring::Entry::store_status().is_ok() {
            // Distinct accounts per data directory, so NEXUS_HOME instances
            // don't share a device key.
            let h = Sha256::digest(dir.to_string_lossy().as_bytes());
            let suffix: String = h[..6].iter().map(|b| format!("{b:02x}")).collect();
            return Self::Os {
                account_suffix: suffix,
            };
        }
        Self::File {
            dir: dir.to_path_buf(),
        }
    }

    pub fn file(dir: &Path) -> Self {
        Self::File {
            dir: dir.to_path_buf(),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Os { .. } if cfg!(target_os = "macos") => "macOS Keychain",
            Self::Os { .. } if cfg!(windows) => "Windows Credential Manager",
            Self::Os { .. } => "OS key store",
            Self::File { .. } => "file (owner-only)",
        }
    }

    fn entry(&self, name: &str) -> Result<keyring::Entry> {
        let Self::Os { account_suffix } = self else {
            unreachable!()
        };
        keyring::Entry::new(SERVICE, &format!("{name}-{account_suffix}"))
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    pub fn get(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        match self {
            Self::Os { .. } => match self.entry(name)?.get_secret() {
                Ok(v) => Ok(Some(Zeroizing::new(v))),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("reading {name} from key store: {e}")),
            },
            Self::File { dir } => {
                let p = dir.join(name);
                match std::fs::read(&p) {
                    Ok(v) => Ok(Some(Zeroizing::new(v))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
                }
            }
        }
    }

    pub fn set(&self, name: &str, value: &[u8]) -> Result<()> {
        match self {
            Self::Os { .. } => self
                .entry(name)?
                .set_secret(value)
                .map_err(|e| anyhow::anyhow!("writing {name} to key store: {e}")),
            Self::File { dir } => write_private(&dir.join(name), value),
        }
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        match self {
            Self::Os { .. } => match self.entry(name)?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(anyhow::anyhow!("deleting {name}: {e}")),
            },
            Self::File { dir } => match std::fs::remove_file(dir.join(name)) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            },
        }
    }
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("tmp");
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
    }
    #[cfg(not(unix))]
    std::fs::write(&tmp, data)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Load the device identity from the key store, migrating a legacy
/// `device.key` file into it, or create a new one.
pub fn load_identity(store: &KeyStore, dir: &Path) -> Result<(nexus_proto::tls::Identity, bool)> {
    use nexus_proto::tls::Identity;
    const NAME: &str = "device.key";
    if let Some(k) = store.get(NAME)? {
        return Ok((Identity::from_pkcs8(k)?, false));
    }
    let legacy = dir.join(NAME);
    if matches!(store, KeyStore::Os { .. }) && legacy.exists() {
        let bytes = Zeroizing::new(std::fs::read(&legacy)?);
        let id = Identity::from_pkcs8(bytes.clone())?;
        store.set(NAME, &bytes)?;
        // Only delete the file once the key store round-trips it.
        if store.get(NAME)?.as_deref().map(|v| v.as_slice()) == Some(bytes.as_slice()) {
            std::fs::remove_file(&legacy)?;
            tracing::info!("moved device key into the {}", store.backend_name());
        }
        return Ok((id, false));
    }
    let id = Identity::generate()?;
    store.set(NAME, &id.to_pkcs8())?;
    Ok((id, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("nexus-ks-{}", std::process::id()));
        let s = KeyStore::file(&dir);
        assert!(s.get("x").unwrap().is_none());
        s.set("x", b"secret").unwrap();
        assert_eq!(s.get("x").unwrap().unwrap().as_slice(), b"secret");
        let (a, created) = load_identity(&s, &dir).unwrap();
        assert!(created);
        let (b, created) = load_identity(&s, &dir).unwrap();
        assert!(!created);
        assert_eq!(a.public(), b.public());
        s.delete("x").unwrap();
        assert!(s.get("x").unwrap().is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("device.key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "secret files must be owner-only");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
