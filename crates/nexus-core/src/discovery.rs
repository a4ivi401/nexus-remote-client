//! LAN discovery over mDNS (`_nexus._udp.local.`). Works with no internet
//! and no server. Discovery results are *untrusted hints*: a LAN attacker
//! can advertise anything, so connecting still requires PAKE or a pinned key.

use anyhow::Result;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use nexus_proto::identity::Fingerprint;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq)]
pub struct LanPeer {
    pub name: String,
    pub fingerprint: Fingerprint,
    pub addrs: Vec<SocketAddr>,
}

/// Cheap, cloneable, thread-safe view of the devices found so far.
#[derive(Clone, Default)]
pub struct LanView(Arc<Mutex<HashMap<String, LanPeer>>>);

impl LanView {
    pub fn contains(&self, fp: &Fingerprint) -> bool {
        self.0
            .lock()
            .unwrap()
            .values()
            .any(|p| p.fingerprint == *fp)
    }
}

pub struct Discovery {
    daemon: ServiceDaemon,
    peers: Arc<Mutex<HashMap<String, LanPeer>>>,
}

impl Discovery {
    /// Start browsing, and advertise ourselves if `advertise` is set.
    pub fn start(
        own_fp: Fingerprint,
        name: &str,
        port: u16,
        advertise: bool,
        on_change: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        if advertise {
            let short = &own_fp.to_hex()[..12];
            let instance = format!("{}-{short}", sanitize(name));
            let host = format!("nexus-{short}.local.");
            let props = [("fp", own_fp.to_hex()), ("name", name.to_string())];
            let info = ServiceInfo::new(
                nexus_proto::MDNS_SERVICE,
                &instance,
                &host,
                "",
                port,
                &props[..],
            )?
            .enable_addr_auto();
            daemon.register(info)?;
        }

        let peers: Arc<Mutex<HashMap<String, LanPeer>>> = Arc::default();
        let rx = daemon.browse(nexus_proto::MDNS_SERVICE)?;
        let p = peers.clone();
        std::thread::Builder::new()
            .name("mdns-browse".into())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    match ev {
                        ServiceEvent::ServiceResolved(info) => {
                            let Some(fp) = info
                                .get_property_val_str("fp")
                                .and_then(Fingerprint::from_hex)
                            else {
                                continue;
                            };
                            if fp == own_fp {
                                continue;
                            }
                            let name = info.get_property_val_str("name").unwrap_or("?").to_string();
                            let mut addrs: Vec<SocketAddr> = info
                                .get_addresses_v4()
                                .into_iter()
                                .map(|ip| SocketAddr::new(IpAddr::V4(ip), info.get_port()))
                                .collect();
                            addrs.sort();
                            p.lock().unwrap().insert(
                                info.get_fullname().to_string(),
                                LanPeer {
                                    name,
                                    fingerprint: fp,
                                    addrs,
                                },
                            );
                            on_change();
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => {
                            p.lock().unwrap().remove(&fullname);
                            on_change();
                        }
                        _ => {}
                    }
                }
            })?;
        Ok(Self { daemon, peers })
    }

    /// A handle that outlives borrows of `self` (for background tasks).
    pub fn view(&self) -> LanView {
        LanView(self.peers.clone())
    }

    pub fn peers(&self) -> Vec<LanPeer> {
        let mut v: Vec<_> = self.peers.lock().unwrap().values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(40)
        .collect()
}
