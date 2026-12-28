//! Persistent settings and the address book.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub device_name: String,
    pub p2p_port: u16,
    /// Allow incoming connections (this machine acts as host).
    pub accept_incoming: bool,
    /// Rendezvous server `host[:port]`; empty = LAN only.
    pub server: String,
    /// Pinned server key (hex). Empty = trust on first use, then saved here.
    pub server_key: String,
    /// Registration token for private servers.
    pub server_token: String,
    /// Unattended access with the password (record lives in the key store).
    pub unattended: bool,
    /// Unattended sessions may control mouse/keyboard (else view only).
    pub unattended_control: bool,
    /// Viewer devices this host trusts.
    pub trusted: Vec<crate::host::TrustedDevice>,
    pub address_book: Vec<BookEntry>,
    /// Viewer: share the clipboard when the host allows it.
    pub share_clipboard: bool,
    /// Viewer: video limits.
    pub quality: Quality,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Low,
    #[default]
    Normal,
    High,
}

impl Quality {
    /// (frames per second, kbit/s)
    pub fn limits(self) -> (u8, u32) {
        match self {
            Self::Low => (15, 1_500),
            Self::Normal => (30, 6_000),
            Self::High => (60, 16_000),
        }
    }
}

impl Config {
    /// Rendezvous settings, if a server is configured.
    pub fn rdv(&self) -> Option<crate::rendezvous::RdvConfig> {
        let server = self.server.trim();
        if server.is_empty() {
            return None;
        }
        Some(crate::rendezvous::RdvConfig {
            server: server.to_string(),
            server_fp: nexus_proto::identity::Fingerprint::from_hex(&self.server_key),
            token: Some(self.server_token.trim().to_string()).filter(|t| !t.is_empty()),
            caps: nexus_proto::rdv::Caps {
                host: self.accept_incoming,
                wol_relay: self.accept_incoming,
            },
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BookEntry {
    pub name: String,
    #[serde(default)]
    pub addr: Option<SocketAddr>,
    /// Hex fingerprint learned after a successful authenticated session.
    /// Subsequent connections pin it.
    pub fingerprint: String,
    /// Server-assigned ID, for connecting from outside the LAN.
    #[serde(default)]
    pub device_id: Option<u32>,
    /// For Wake-on-LAN.
    pub macs: Vec<String>,
    /// Fingerprint (hex) of another address-book computer in this one's
    /// network that sends the Wake-on-LAN packet when we are not on that
    /// network ourselves.
    #[serde(default)]
    pub wake_via: Option<String>,
}

impl BookEntry {
    /// Other entries that live on the same /24 as this one, judging by their
    /// last known LAN addresses. Good candidates for `wake_via`.
    pub fn relay_candidates<'a>(&self, book: &'a [BookEntry]) -> Vec<&'a BookEntry> {
        fn net(a: &SocketAddr) -> Option<[u8; 3]> {
            match a.ip() {
                std::net::IpAddr::V4(v) if v.is_private() => {
                    let o = v.octets();
                    Some([o[0], o[1], o[2]])
                }
                _ => None,
            }
        }
        let Some(mine) = self.addr.as_ref().and_then(net) else {
            return Vec::new();
        };
        book.iter()
            .filter(|e| e.fingerprint != self.fingerprint)
            .filter(|e| e.addr.as_ref().and_then(net) == Some(mine))
            .collect()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device_name: hostname::get()
                .ok()
                .and_then(|h| h.into_string().ok())
                .unwrap_or_else(|| "nexus".into()),
            p2p_port: nexus_proto::DEFAULT_P2P_PORT,
            accept_incoming: true,
            server: String::new(),
            server_key: String::new(),
            server_token: String::new(),
            unattended: false,
            unattended_control: true,
            trusted: Vec::new(),
            address_book: Vec::new(),
            share_clipboard: true,
            quality: Quality::Normal,
        }
    }
}

/// Data directory. `NEXUS_HOME` overrides it (multiple instances, tests).
pub fn data_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("NEXUS_HOME") {
        return PathBuf::from(p);
    }
    directories::ProjectDirs::from("org", "Nexus", "NexusRemote")
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".nexus"))
}

impl Config {
    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join("config.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("config.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, dir.join("config.json"))?;
        Ok(())
    }

    /// Insert or update an entry, keyed by fingerprint.
    pub fn remember(&mut self, entry: BookEntry) {
        if let Some(e) = self
            .address_book
            .iter_mut()
            .find(|e| e.fingerprint == entry.fingerprint)
        {
            *e = entry;
        } else {
            self.address_book.push(entry);
        }
    }
}

/// Name of the OPAQUE password record in the key store.
pub const PASSWORD_SECRET: &str = "password.opaque";

impl Config {
    pub fn unattended_permissions(&self) -> nexus_proto::p2p::Permissions {
        use nexus_proto::p2p::Permissions;
        if self.unattended_control {
            // Whoever may control this computer could send a magic packet
            // from it anyway.
            Permissions {
                view: true,
                control: true,
                clipboard: true,
                wake: true,
                ..Default::default()
            }
        } else {
            Permissions::VIEW_ONLY
        }
    }
}

/// Everything a host needs at startup: key store, audit log, policy and
/// security state restored from disk.
pub struct HostProfile {
    pub keystore: crate::keystore::KeyStore,
    pub audit: std::sync::Arc<crate::audit::AuditLog>,
}

impl HostProfile {
    pub fn open(dir: &Path) -> Self {
        Self {
            keystore: crate::keystore::KeyStore::open(dir),
            audit: std::sync::Arc::new(crate::audit::AuditLog::open(Some(dir.join("audit.log")))),
        }
    }

    /// Apply persisted security settings to a freshly started host.
    pub fn restore(&self, cfg: &Config, host: &crate::host::HostHandle) {
        match self.keystore.get(PASSWORD_SECRET) {
            Ok(Some(rec)) => {
                if let Err(e) = host.load_password_record(&rec) {
                    tracing::error!("ignoring unattended password: {e:#}");
                }
            }
            Ok(None) => {}
            Err(e) => tracing::error!("key store: {e:#}"),
        }
        host.set_unattended(
            cfg.unattended && host.has_password(),
            cfg.unattended_permissions(),
        );
        host.set_trusted(cfg.trusted.clone());
    }
}
