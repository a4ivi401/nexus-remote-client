//! Sending Wake-on-LAN magic packets into the local network.

use anyhow::Result;
use nexus_proto::wol::{MacAddr, WOL_PORTS, magic_packet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// Broadcast a magic packet on the limited broadcast address and on every
/// interface's directed broadcast address, to ports 9 and 7.
pub fn send_magic(mac: MacAddr, secure_on: Option<[u8; 6]>) -> Result<usize> {
    anyhow::ensure!(mac.is_unicast(), "{mac} is not a unicast MAC address");
    let pkt = magic_packet(mac, secure_on);
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    sock.set_broadcast(true)?;

    let mut targets = vec![Ipv4Addr::BROADCAST];
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        if !iface.is_loopback()
            && let if_addrs::IfAddr::V4(v4) = &iface.addr
            && let Some(b) = v4.broadcast
            && !targets.contains(&b)
        {
            targets.push(b);
        }
    }

    let mut sent = 0;
    for ip in targets {
        for port in WOL_PORTS {
            match sock.send_to(&pkt, SocketAddr::new(IpAddr::V4(ip), port)) {
                Ok(_) => sent += 1,
                Err(e) => tracing::debug!("WoL to {ip}:{port} failed: {e}"),
            }
        }
    }
    anyhow::ensure!(
        sent > 0,
        "could not send Wake-on-LAN packet on any interface"
    );
    tracing::info!("sent Wake-on-LAN for {mac} ({sent} packets)");
    Ok(sent)
}

/// MAC addresses of this machine's wake-capable interfaces (best effort).
pub fn local_macs() -> Vec<MacAddr> {
    match mac_address::get_mac_address() {
        Ok(Some(m)) => vec![MacAddr(m.bytes())]
            .into_iter()
            .filter(|m| m.is_unicast())
            .collect(),
        _ => Vec::new(),
    }
}
