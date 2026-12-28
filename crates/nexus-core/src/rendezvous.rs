//! Rendezvous client: keeps a registration with the self-hosted server,
//! brokers outgoing connections by device ID, and prepares the host side
//! (hole punching + relay binding) for incoming ones.
//!
//! The server is untrusted: it only gives *hints* (addresses, peer key).
//! Peers still authenticate each other end-to-end with PAKE.

use crate::node::Node;
use crate::tls;
use anyhow::{Context, Result, anyhow, bail};
use nexus_proto::frame::{MAX_RDV, read_frame, write_frame};
use nexus_proto::identity::{DeviceId, Fingerprint, SessionToken};
use nexus_proto::mux::{MuxPacket, RelayRole};
use nexus_proto::rdv::{Caps, ClientMsg, ErrorCode, Rendezvous, ServerMsg};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Clone, Debug)]
pub struct RdvConfig {
    /// `host:port` (port defaults to 7700).
    pub server: String,
    /// Pinned server key. `None` = trust on first use; the learned key is
    /// reported via [`RdvStatus::Online::server_fp`] so the caller can save it.
    pub server_fp: Option<Fingerprint>,
    /// Registration token for private servers.
    pub token: Option<String>,
    pub caps: Caps,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RdvStatus {
    Disabled,
    Connecting,
    Online {
        device_id: DeviceId,
        observed: SocketAddr,
        server_fp: Fingerprint,
    },
    Error(String),
}

type Pending = Arc<Mutex<HashMap<DeviceId, oneshot::Sender<Result<Rendezvous, ErrorCode>>>>>;
type PresenceSlot = Arc<Mutex<Option<oneshot::Sender<Vec<DeviceId>>>>>;

#[derive(Clone)]
pub struct RdvClient {
    status: watch::Receiver<RdvStatus>,
    cmd: mpsc::UnboundedSender<ClientMsg>,
    pending: Pending,
    presence: PresenceSlot,
    stop: Arc<watch::Sender<bool>>,
}

impl RdvClient {
    pub fn start(node: Arc<Node>, cfg: RdvConfig) -> Self {
        let (status_tx, status) = watch::channel(RdvStatus::Connecting);
        let (cmd, cmd_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        let pending: Pending = Arc::default();
        let presence: PresenceSlot = Arc::default();
        tokio::spawn(supervise(
            node,
            cfg,
            status_tx,
            cmd_rx,
            pending.clone(),
            presence.clone(),
            stop_rx,
        ));
        Self {
            status,
            cmd,
            pending,
            presence,
            stop: Arc::new(stop_tx),
        }
    }

    pub fn status(&self) -> RdvStatus {
        self.status.borrow().clone()
    }

    pub fn watch(&self) -> watch::Receiver<RdvStatus> {
        self.status.clone()
    }

    /// Wait until registered (or `timeout`).
    pub async fn online(&self, timeout: Duration) -> Result<DeviceId> {
        let mut w = self.status.clone();
        let r = tokio::time::timeout(
            timeout,
            w.wait_for(|s| matches!(s, RdvStatus::Online { .. })),
        )
        .await;
        match r {
            Ok(Ok(s)) => match &*s {
                RdvStatus::Online { device_id, .. } => Ok(*device_id),
                _ => unreachable!(),
            },
            _ => Err(anyhow!("not connected to the server ({:?})", self.status())),
        }
    }

    /// Ask the server to broker a connection to `target`.
    pub async fn request(&self, target: DeviceId) -> Result<Rendezvous, ErrorCode> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(target, tx);
        let local_addrs = Vec::new(); // filled in by the session task
        if self
            .cmd
            .send(ClientMsg::Connect {
                target,
                local_addrs,
            })
            .is_err()
        {
            return Err(ErrorCode::Internal);
        }
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(r)) => r,
            _ => {
                self.pending.lock().unwrap().remove(&target);
                Err(ErrorCode::Internal)
            }
        }
    }

    /// Which of `ids` are online right now.
    pub async fn presence(&self, ids: Vec<DeviceId>) -> Result<Vec<DeviceId>> {
        let (tx, rx) = oneshot::channel();
        *self.presence.lock().unwrap() = Some(tx);
        self.cmd
            .send(ClientMsg::Presence { ids })
            .map_err(|_| anyhow!("not connected"))?;
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| anyhow!("server did not answer"))?
            .map_err(|_| anyhow!("connection lost"))
    }

    pub fn shutdown(&self) {
        let _ = self.stop.send(true);
    }
}

impl Drop for RdvClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self.stop) == 1 {
            let _ = self.stop.send(true);
        }
    }
}

/// `host[:port]` -> IPv4 socket address (the node socket is IPv4).
pub async fn resolve(server: &str) -> Result<SocketAddr> {
    let s = server.trim();
    let with_port = if s
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
    {
        s.to_string()
    } else {
        format!("{s}:{}", nexus_proto::DEFAULT_RDV_PORT)
    };
    tokio::net::lookup_host(&with_port)
        .await
        .with_context(|| format!("resolving {with_port}"))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| anyhow!("{with_port} has no IPv4 address"))
}

async fn supervise(
    node: Arc<Node>,
    mut cfg: RdvConfig,
    status: watch::Sender<RdvStatus>,
    mut cmd_rx: mpsc::UnboundedReceiver<ClientMsg>,
    pending: Pending,
    presence: PresenceSlot,
    mut stop: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let _ = status.send(RdvStatus::Connecting);
        let started = Instant::now();
        let r = tokio::select! {
            r = session(&node, &mut cfg, &status, &mut cmd_rx, &pending, &presence) => r,
            _ = stop.wait_for(|s| *s) => return,
        };
        let msg = match r {
            Ok(()) => "server closed the connection".to_string(),
            Err(e) => format!("{e:#}"),
        };
        tracing::warn!("rendezvous: {msg}");
        let _ = status.send(RdvStatus::Error(msg));
        for (_, tx) in pending.lock().unwrap().drain() {
            let _ = tx.send(Err(ErrorCode::Internal));
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn session(
    node: &Arc<Node>,
    cfg: &mut RdvConfig,
    status: &watch::Sender<RdvStatus>,
    cmd_rx: &mut mpsc::UnboundedReceiver<ClientMsg>,
    pending: &Pending,
    presence: &PresenceSlot,
) -> Result<()> {
    let server_addr = resolve(&cfg.server).await?;
    let conn = node
        .dial(
            server_addr,
            nexus_proto::ALPN_RDV,
            cfg.server_fp,
            Duration::from_secs(8),
        )
        .await?;
    let server_fp = tls::peer_key(&conn)?.fingerprint();
    if cfg.server_fp.is_none() {
        tracing::info!("rendezvous server key {server_fp} (trusted on first use)");
        cfg.server_fp = Some(server_fp); // pin for reconnects
    }
    let (mut tx, mut rx) = conn.open_bi().await?;
    write_frame(
        &mut tx,
        &ClientMsg::Hello {
            proto: nexus_proto::PROTO_VERSION,
            agent: format!("nexus/{}", env!("CARGO_PKG_VERSION")),
            token: cfg.token.clone(),
        },
        MAX_RDV,
    )
    .await?;
    let (device_id, observed, relay_addr) =
        match read_frame::<ServerMsg, _>(&mut rx, MAX_RDV).await? {
            Some(ServerMsg::Welcome {
                proto,
                device_id,
                observed_addr,
                relay_addr,
            }) => {
                if proto != nexus_proto::PROTO_VERSION {
                    bail!("server speaks protocol v{proto}");
                }
                (
                    device_id,
                    observed_addr,
                    normalize_relay(relay_addr, server_addr),
                )
            }
            Some(ServerMsg::Error { code, message }) => bail!("server refused: {code:?} {message}"),
            other => bail!("unexpected server reply {other:?}"),
        };
    let p2p_port = node.local_addr()?.port();
    write_frame(
        &mut tx,
        &ClientMsg::Register {
            local_addrs: node.local_candidates(),
            p2p_port,
            caps: cfg.caps.clone(),
        },
        MAX_RDV,
    )
    .await?;
    let _ = status.send(RdvStatus::Online {
        device_id,
        observed,
        server_fp,
    });
    tracing::info!("registered as {device_id} (observed {observed}, relay {relay_addr})");

    let mut ping = tokio::time::interval(Duration::from_secs(20));
    let mut seq = 0u64;
    loop {
        tokio::select! {
            _ = ping.tick() => {
                seq += 1;
                write_frame(&mut tx, &ClientMsg::Ping { seq }, MAX_RDV).await?;
            }
            c = cmd_rx.recv() => {
                let Some(mut c) = c else { return Ok(()) };
                if let ClientMsg::Connect { local_addrs, .. } = &mut c {
                    *local_addrs = node.local_candidates();
                }
                write_frame(&mut tx, &c, MAX_RDV).await?;
            }
            m = read_frame::<ServerMsg, _>(&mut rx, MAX_RDV) => match m? {
                None => return Ok(()),
                Some(ServerMsg::PeerInfo { target, mut rendezvous }) => {
                    rendezvous.relay_addr = normalize_relay(rendezvous.relay_addr, server_addr);
                    if let Some(tx) = pending.lock().unwrap().remove(&target) {
                        let _ = tx.send(Ok(rendezvous));
                    }
                }
                Some(ServerMsg::ConnectFailed { target, code }) => {
                    if let Some(tx) = pending.lock().unwrap().remove(&target) {
                        let _ = tx.send(Err(code));
                    }
                }
                Some(ServerMsg::IncomingPeer { from, mut rendezvous }) => {
                    rendezvous.relay_addr = normalize_relay(rendezvous.relay_addr, server_addr);
                    tracing::info!("incoming connection request from {from}");
                    tokio::spawn(prepare_host(node.clone(), rendezvous));
                }
                Some(ServerMsg::Presence { online }) => {
                    if let Some(tx) = presence.lock().unwrap().take() {
                        let _ = tx.send(online);
                    }
                }
                Some(ServerMsg::Error { code, message }) => tracing::warn!("server error {code:?}: {message}"),
                Some(_) => {}
            }
        }
    }
}

fn normalize_relay(relay: SocketAddr, server: SocketAddr) -> SocketAddr {
    if relay.ip().is_unspecified() {
        SocketAddr::new(server.ip(), relay.port())
    } else {
        relay
    }
}

fn filter_v4(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut v: Vec<SocketAddr> = addrs
        .iter()
        .copied()
        .filter(|a| matches!(a.ip(), IpAddr::V4(_)))
        .take(8)
        .collect();
    v.dedup();
    v
}

/// Host side: open our NAT towards the viewer and bind to the relay so the
/// viewer can reach us either way. Runs for a bounded time.
async fn prepare_host(node: Arc<Node>, rv: Rendezvous) {
    let peers = filter_v4(&rv.peer_addrs);
    let punch = tokio::spawn(punch(node.clone(), rv.token, peers, Duration::from_secs(6)));
    if let Err(e) = bind_relay(
        &node,
        rv.token,
        RelayRole::Host,
        rv.relay_addr,
        Duration::from_secs(20),
    )
    .await
    {
        tracing::debug!("relay not used: {e:#}");
    }
    let _ = punch.await;
}

/// Send `Punch` packets to all candidates every 200 ms for `dur`.
pub async fn punch(node: Arc<Node>, token: SessionToken, addrs: Vec<SocketAddr>, dur: Duration) {
    let end = Instant::now() + dur;
    let mut nonce = 0u64;
    while Instant::now() < end {
        nonce += 1;
        for a in &addrs {
            node.send_mux(*a, &MuxPacket::Punch { token, nonce });
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Bind `token` on the relay until the other side is bound too.
pub async fn bind_relay(
    node: &Node,
    token: SessionToken,
    role: RelayRole,
    relay: SocketAddr,
    timeout: Duration,
) -> Result<()> {
    let mut rx = node.subscribe(token);
    let end = Instant::now() + timeout;
    let result = loop {
        if Instant::now() >= end {
            break Err(anyhow!("relay pairing timed out"));
        }
        node.send_mux(relay, &MuxPacket::RelayBind { token, role });
        let wait = tokio::time::sleep(Duration::from_millis(500));
        tokio::pin!(wait);
        let paired = loop {
            tokio::select! {
                _ = &mut wait => break false,
                m = rx.recv() => match m {
                    Some((from, MuxPacket::RelayBound { paired: true, .. })) if from == relay => break true,
                    Some(_) => continue,
                    None => break false,
                }
            }
        };
        if paired {
            break Ok(());
        }
    };
    node.unsubscribe(&token);
    result
}
