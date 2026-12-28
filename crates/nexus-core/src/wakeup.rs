//! Waking a computer that is switched off: directly when we share its
//! network, and through another trusted Nexus computer in *its* network when
//! we do not. The server never sends Wake-on-LAN — it is not on that LAN.

use crate::config::BookEntry;
use crate::discovery::LanView;
use crate::node::Node;
use crate::rendezvous::RdvClient;
use crate::viewer::{ConnectParams, Route, WakeError, wake_via};
use anyhow::Result;
use nexus_proto::identity::{DeviceId, Fingerprint};
use nexus_proto::wol::MacAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How a wake-up attempt went, per path.
#[derive(Debug)]
pub struct WakeReport {
    /// Our own broadcast (useful when we are on the target's network).
    pub local: Result<usize>,
    /// Through the relay computer, if one is configured.
    pub remote: Option<Result<(), WakeError>>,
}

impl WakeReport {
    pub fn any_sent(&self) -> bool {
        matches!(self.local, Ok(n) if n > 0) || matches!(self.remote, Some(Ok(())))
    }

    pub fn describe(&self, target: &str, relay: Option<&str>) -> String {
        let mut parts = Vec::new();
        match &self.local {
            Ok(_) => parts.push("broadcast on this network".to_string()),
            Err(e) => parts.push(format!("local broadcast failed ({e:#})")),
        }
        match (&self.remote, relay) {
            (Some(Ok(())), Some(r)) => parts.push(format!("sent from {r}")),
            (Some(Err(e)), Some(r)) => parts.push(format!("{r}: {e}")),
            _ => {}
        }
        format!("Wake-on-LAN for {target}: {}", parts.join("; "))
    }
}

/// Route to reach an address-book computer: by ID through the server when
/// possible, else its last LAN address.
pub fn route_to(entry: &BookEntry, rdv: Option<&RdvClient>) -> Option<Route> {
    match (entry.device_id.and_then(DeviceId::new), rdv, entry.addr) {
        (Some(id), Some(rdv), _) => Some(Route::Server {
            rdv: rdv.clone(),
            target: id,
            force_relay: false,
        }),
        (_, _, Some(addr)) => Some(Route::Direct(addr)),
        _ => None,
    }
}

/// Wake `target`: always broadcast locally (cheap, and right when we are on
/// its network), and also ask `relay` to do it from inside the target's LAN.
pub async fn wake(
    node: &Arc<Node>,
    rdv: Option<&RdvClient>,
    target: &BookEntry,
    relay: Option<&BookEntry>,
    my_name: &str,
) -> Result<WakeReport> {
    let macs: Vec<MacAddr> = target.macs.iter().filter_map(|m| m.parse().ok()).collect();
    anyhow::ensure!(
        !macs.is_empty(),
        "no MAC address known for {} — connect to it once while it is on",
        target.name
    );

    let mut local = Err(anyhow::anyhow!("no MAC"));
    for m in &macs {
        local = crate::wol::send_magic(*m, None);
    }

    let remote = match relay {
        None => None,
        Some(r) => {
            let Some(route) = route_to(r, rdv) else {
                return Ok(WakeReport {
                    local,
                    remote: Some(Err(WakeError::Connect(
                        crate::viewer::ConnectError::Server(format!("no way to reach {}", r.name)),
                    ))),
                });
            };
            let p = ConnectParams {
                route,
                expected: Fingerprint::from_hex(&r.fingerprint),
                code: String::new(), // trusted-device login
                my_name: my_name.to_string(),
            };
            let res = wake_via(node, p, &macs, None).await;
            Some(res)
        }
    };
    Ok(WakeReport { local, remote })
}

/// Poll until `target` shows up (server presence, or mDNS on our LAN).
pub async fn wait_online(
    rdv: Option<&RdvClient>,
    lan: Option<&LanView>,
    target: &BookEntry,
    timeout: Duration,
) -> bool {
    let end = Instant::now() + timeout;
    let id = target.device_id.and_then(DeviceId::new);
    while Instant::now() < end {
        if let (Some(rdv), Some(id)) = (rdv, id)
            && rdv.presence(vec![id]).await.is_ok_and(|v| v.contains(&id))
        {
            return true;
        }
        if let Some(d) = lan
            && Fingerprint::from_hex(&target.fingerprint).is_some_and(|fp| d.contains(&fp))
        {
            return true;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    false
}
