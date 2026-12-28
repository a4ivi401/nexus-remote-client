//! The local QUIC endpoint and its UDP socket.
//!
//! One UDP socket carries everything: the rendezvous connection, direct
//! peer connections, relayed connections and NXP service packets (hole
//! punching, relay binding). Sharing the socket is what makes hole punching
//! work: the NAT mapping the server observed is the one peers aim at.

use crate::identity::Identity;
use crate::tls;
use anyhow::{Context, Result};
use nexus_proto::identity::{Fingerprint, SessionToken};
use nexus_proto::mux::{self, MuxPacket};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Connection, Endpoint, EndpointConfig, TransportConfig, UdpPoller};
use std::collections::HashMap;
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, ready};
use std::time::Duration;
use tokio::sync::mpsc;

type MuxTx = mpsc::UnboundedSender<(SocketAddr, MuxPacket)>;

/// UDP socket wrapper that diverts NXP service packets away from QUIC.
pub struct MuxSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    tx: MuxTx,
}

impl fmt::Debug for MuxSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MuxSocket")
            .field("inner", &self.inner)
            .finish()
    }
}

impl MuxSocket {
    /// Best-effort send of a service packet (packets are repeated anyway).
    pub fn send_mux(&self, to: SocketAddr, p: &MuxPacket) {
        let bytes = mux::encode(p);
        let t = Transmit {
            destination: to,
            ecn: None,
            contents: &bytes,
            segment_size: None,
            src_ip: None,
        };
        if let Err(e) = self.inner.try_send(&t) {
            tracing::trace!("mux send to {to} failed: {e}");
        }
    }
}

impl AsyncUdpSocket for MuxSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut TaskContext,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            let n = ready!(self.inner.poll_recv(cx, bufs, meta))?;
            let mut kept = 0;
            for i in 0..n {
                let m = meta[i];
                let stride = if m.stride == 0 { m.len } else { m.stride };
                let mut has_quic = false;
                for seg in bufs[i][..m.len].chunks(stride.max(1)) {
                    if mux::is_mux(seg) {
                        if let Some(p) = mux::decode(seg) {
                            let _ = self.tx.send((m.addr, p));
                        }
                    } else {
                        has_quic = true;
                    }
                }
                // Mixed GRO batches are passed through whole; QUIC discards
                // the service segments as undecodable.
                if has_quic {
                    if kept != i {
                        let (lo, hi) = bufs.split_at_mut(i);
                        lo[kept][..m.len].copy_from_slice(&hi[0][..m.len]);
                        meta[kept] = m;
                    }
                    kept += 1;
                }
            }
            if kept > 0 {
                return Poll::Ready(Ok(kept));
            }
            // Everything was service traffic: poll again (registers the waker).
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

type Subs = Arc<Mutex<HashMap<SessionToken, MuxTx>>>;

pub struct Node {
    pub endpoint: Endpoint,
    pub identity: Arc<Identity>,
    socket: Arc<MuxSocket>,
    subs: Subs,
}

fn transport() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(4)));
    t.max_idle_timeout(Some(Duration::from_secs(20).try_into().unwrap()));
    t.datagram_receive_buffer_size(Some(256 * 1024));
    t.max_concurrent_uni_streams(16u32.into());
    t.max_concurrent_bidi_streams(4u32.into());
    // Keep little unsent data queued: queued video is latency, and a blocked
    // write is how the host notices congestion. Adjusted per session, see `rate`.
    t.send_window(384 * 1024);
    // Video: allow a few MB in flight per stream / connection.
    t.stream_receive_window((8u32 * 1024 * 1024).into());
    t.receive_window((16u32 * 1024 * 1024).into());
    Arc::new(t)
}

impl Node {
    /// Bind on `port` (all IPv4 interfaces); falls back to an ephemeral port
    /// if it is taken (e.g. a second instance on the same machine).
    pub fn bind(identity: Arc<Identity>, port: u16) -> Result<Self> {
        let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))
            .or_else(|e| {
                tracing::warn!("UDP port {port} unavailable ({e}); using an ephemeral port");
                UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            })
            .context("binding UDP socket")?;
        Self::with_socket(identity, socket)
    }

    pub fn with_socket(identity: Arc<Identity>, socket: UdpSocket) -> Result<Self> {
        let runtime = quinn::default_runtime().context("no async runtime")?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let socket = Arc::new(MuxSocket {
            inner: runtime.wrap_udp_socket(socket)?,
            tx,
        });

        let mut ep_cfg = EndpointConfig::default();
        // Service packets are told apart by the QUIC fixed bit.
        ep_cfg.grease_quic_bit(false);
        let crypto = tls::server_config(&identity, nexus_proto::ALPN_P2P)?;
        let mut server =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(crypto)?));
        server.transport_config(transport());
        server.migration(false);
        let endpoint =
            Endpoint::new_with_abstract_socket(ep_cfg, Some(server), socket.clone(), runtime)?;

        // Dispatch service packets: answer punches, route the rest by token.
        let subs: Subs = Arc::default();
        let (s, sock) = (subs.clone(), socket.clone());
        tokio::spawn(async move {
            while let Some((from, p)) = rx.recv().await {
                let token = match &p {
                    MuxPacket::Punch { token, nonce } => {
                        sock.send_mux(
                            from,
                            &MuxPacket::PunchAck {
                                token: *token,
                                nonce: *nonce,
                            },
                        );
                        *token
                    }
                    MuxPacket::PunchAck { token, .. } | MuxPacket::RelayBound { token, .. } => {
                        *token
                    }
                    MuxPacket::RelayBind { .. } => continue,
                };
                let tx = s.lock().unwrap().get(&token).cloned();
                if let Some(tx) = tx
                    && tx.send((from, p)).is_err()
                {
                    s.lock().unwrap().remove(&token);
                }
            }
        });

        Ok(Self {
            endpoint,
            identity,
            socket,
            subs,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    /// Local candidate addresses (LAN IPs with our port).
    pub fn local_candidates(&self) -> Vec<SocketAddr> {
        let port = self.local_addr().map(|a| a.port()).unwrap_or(0);
        local_ipv4()
            .into_iter()
            .map(|ip| SocketAddr::new(IpAddr::V4(ip), port))
            .collect()
    }

    pub fn send_mux(&self, to: SocketAddr, p: &MuxPacket) {
        self.socket.send_mux(to, p);
    }

    /// Receive service packets for `token` until the receiver is dropped.
    pub fn subscribe(
        &self,
        token: SessionToken,
    ) -> mpsc::UnboundedReceiver<(SocketAddr, MuxPacket)> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subs.lock().unwrap().insert(token, tx);
        rx
    }

    pub fn unsubscribe(&self, token: &SessionToken) {
        self.subs.lock().unwrap().remove(token);
    }

    /// Dial a peer (ALPN `nxp-p2p/1`). With `expected`, the TLS handshake
    /// fails unless the peer holds exactly that key.
    pub async fn connect_peer(
        &self,
        addr: SocketAddr,
        expected: Option<Fingerprint>,
    ) -> Result<Connection> {
        self.dial(
            addr,
            nexus_proto::ALPN_P2P,
            expected,
            Duration::from_secs(10),
        )
        .await
    }

    pub async fn dial(
        &self,
        addr: SocketAddr,
        alpn: &[u8],
        expected: Option<Fingerprint>,
        timeout: Duration,
    ) -> Result<Connection> {
        let crypto = tls::client_config(&self.identity, alpn, expected)?;
        let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(crypto)?));
        cfg.transport_config(transport());
        let connecting = self.endpoint.connect_with(cfg, addr, tls::SERVER_NAME)?;
        let conn = tokio::time::timeout(timeout, connecting)
            .await
            .with_context(|| format!("connection to {addr} timed out"))?
            .with_context(|| format!("QUIC handshake with {addr} failed"))?;
        Ok(conn)
    }
}

/// Non-loopback, non-link-local IPv4 addresses of this machine.
pub fn local_ipv4() -> Vec<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) if !v4.is_link_local() => Some(v4),
            _ => None,
        })
        .collect()
}
