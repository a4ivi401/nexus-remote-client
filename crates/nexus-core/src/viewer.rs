//! Viewer side: connect, authenticate the host, receive video, send input.

use crate::clipboard::{ClipboardFn, ClipboardSync};
use crate::node::Node;
use crate::rendezvous::{RdvClient, bind_relay, punch};
use crate::tls;
use anyhow::{Result, anyhow};
use nexus_codec::{DecodedFrame, VideoDecoder};
use nexus_proto::auth::{ChannelBinding, ViewerAuth};
use nexus_proto::frame::{
    MAX_CONTROL, MAX_INPUT, MAX_VIDEO, encode_datagram, read_frame, write_frame,
};
use nexus_proto::identity::{DeviceId, Fingerprint, PublicKey};
use nexus_proto::mux::RelayRole;
use nexus_proto::p2p::*;
use nexus_proto::password::ViewerPassword;
use nexus_proto::rdv::ErrorCode;
use quinn::{Connection, RecvStream, SendStream};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("could not reach host: {0:#}")]
    Network(anyhow::Error),
    /// SPAKE2 confirmation failed. Either the code is wrong or someone is
    /// intercepting the connection — the two are indistinguishable by design.
    #[error("wrong code, or the connection is being intercepted")]
    AuthFailed,
    #[error("{}", deny_text(.0))]
    Denied(DenyReason),
    #[error(
        "enter the one-time code (XXXX-XXXX) or the computer's password (at least {} characters)",
        nexus_proto::password::MIN_PASSWORD_LEN
    )]
    BadSecret,
    #[error("protocol error: {0:#}")]
    Protocol(anyhow::Error),
    #[error("{0}")]
    Server(String),
    /// The address book pins a different key than the server reports.
    #[error(
        "the host's key changed since your last session — refusing to connect (possible attack)"
    )]
    KeyChanged,
}

fn deny_text(r: &DenyReason) -> String {
    match r {
        DenyReason::BadCredentials => "wrong code or password".into(),
        DenyReason::Locked { retry_after_secs } => {
            format!("too many failed attempts — the computer is locked for {retry_after_secs} s")
        }
        DenyReason::RejectedByUser => "the person at the computer declined".into(),
        DenyReason::MethodDisabled => {
            "this computer doesn't accept that — enter its one-time code or password".into()
        }
        DenyReason::Busy => "the computer is already in a session".into(),
    }
}

fn denied(r: DenyReason) -> ConnectError {
    match r {
        DenyReason::BadCredentials => ConnectError::AuthFailed,
        r => ConnectError::Denied(r),
    }
}

/// What the user typed into the code/password field.
pub enum Secret {
    /// Empty: log in as a trusted device.
    None,
    Code(zeroize::Zeroizing<String>),
    Password(zeroize::Zeroizing<String>),
}

impl Secret {
    pub fn parse(s: &str) -> Result<Self, ConnectError> {
        let t = s.trim();
        if t.is_empty() {
            Ok(Self::None)
        } else if let Some(c) = nexus_proto::code::normalize(t) {
            Ok(Self::Code(c))
        } else if t.chars().count() >= nexus_proto::password::MIN_PASSWORD_LEN {
            Ok(Self::Password(zeroize::Zeroizing::new(t.to_string())))
        } else {
            Err(ConnectError::BadSecret)
        }
    }
}

/// How to reach the host.
#[derive(Clone)]
pub enum Route {
    /// Known address (LAN, manual IP).
    Direct(SocketAddr),
    /// Through the rendezvous server by device ID: direct path with hole
    /// punching first, relay as fallback.
    Server {
        rdv: RdvClient,
        target: DeviceId,
        force_relay: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathKind {
    Direct,
    Relay,
}

pub struct ConnectParams {
    pub route: Route,
    /// Pin the host key (from the address book). `None` = first contact,
    /// authenticated by the code alone.
    pub expected: Option<Fingerprint>,
    /// One-time code, password, or empty (trusted device).
    pub code: String,
    pub my_name: String,
}

pub enum ViewerCmd {
    Input(Input),
    MouseMove { x: u16, y: u16 },
    Control(Control),
    Disconnect,
}

/// Latest decoded frame plus a counter so the UI can tell it changed.
#[derive(Default)]
pub struct FrameSlot {
    pub frame: Option<DecodedFrame>,
    pub generation: u64,
}

pub struct ViewerSession {
    pub host_key: PublicKey,
    pub host: HostInfo,
    pub monitors: Vec<MonitorInfo>,
    pub permissions: Permissions,
    pub path: PathKind,
    pub remote_addr: SocketAddr,
    pub frame: Arc<Mutex<FrameSlot>>,
    /// Set when the session ends.
    pub closed: Arc<Mutex<Option<String>>>,
    /// Replies to `WakeRequest`, oldest first.
    pub wake_results: Arc<Mutex<Vec<(nexus_proto::wol::MacAddr, bool)>>>,
    clipboard: ClipSlot,
    cmd: mpsc::UnboundedSender<ViewerCmd>,
    conn: Connection,
}

/// Set while clipboard sharing is on.
type ClipSlot = Arc<Mutex<Option<ClipboardSync>>>;

impl ViewerSession {
    /// Turn clipboard sharing on (with a backend) or off. Does nothing if
    /// the host did not grant it.
    pub fn share_clipboard(&self, backend: Option<Arc<ClipboardFn>>) {
        let sync = backend.filter(|_| self.permissions.clipboard).map(|f| {
            let cmd = self.cmd.clone();
            ClipboardSync::start(f, move |text| {
                let _ = cmd.send(ViewerCmd::Control(Control::Clipboard { text }));
            })
        });
        *self.clipboard.lock().unwrap() = sync;
    }

    /// Upper limits for the video; the host adapts below them.
    pub fn set_quality(&self, max_fps: u8, max_bitrate_kbps: u32) {
        self.send(ViewerCmd::Control(Control::SetQuality {
            max_fps,
            max_bitrate_kbps,
        }));
    }

    pub fn send(&self, c: ViewerCmd) {
        let _ = self.cmd.send(c);
    }

    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.lock().unwrap().is_some()
    }
}

impl Drop for ViewerSession {
    fn drop(&mut self) {
        *self.clipboard.lock().unwrap() = None;
        let _ = self.cmd.send(ViewerCmd::Disconnect);
    }
}

async fn recv(r: &mut RecvStream) -> Result<Control> {
    read_frame(r, MAX_CONTROL)
        .await?
        .ok_or_else(|| anyhow!("host closed the control stream"))
}

/// Connect and authenticate. `on_frame` is called (from a worker thread)
/// whenever a new frame is ready — typically `egui::Context::request_repaint`.
pub async fn connect(
    node: &Arc<Node>,
    p: ConnectParams,
    on_frame: Arc<dyn Fn() + Send + Sync>,
) -> Result<ViewerSession, ConnectError> {
    let (conn, path) = establish(node, &p.route, p.expected).await?;
    let remote_addr = conn.remote_address();
    let host_key = tls::peer_key(&conn).map_err(ConnectError::Protocol)?;
    let (mut tx, mut rx) = conn
        .open_bi()
        .await
        .map_err(|e| ConnectError::Network(e.into()))?;

    let proto = |e: anyhow::Error| ConnectError::Protocol(e);
    let io = async {
        write_frame(
            &mut tx,
            &Control::Hello {
                proto: nexus_proto::PROTO_VERSION,
                role: Role::Viewer,
                name: p.my_name,
            },
            MAX_CONTROL,
        )
        .await?;
        let Control::Hello {
            proto,
            role: Role::Host,
            ..
        } = recv(&mut rx).await?
        else {
            return Err(anyhow!("expected host Hello"));
        };
        if proto != nexus_proto::PROTO_VERSION {
            return Err(anyhow!(
                "host speaks protocol v{proto}, we speak v{}",
                nexus_proto::PROTO_VERSION
            ));
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(15), io)
        .await
        .map_err(|_| proto(anyhow!("timeout")))?
        .map_err(proto)?;

    let cb = ChannelBinding {
        exporter: tls::exporter(&conn).map_err(proto)?,
        host_fp: host_key.fingerprint(),
        viewer_fp: node.identity.fingerprint(),
    };
    match Secret::parse(&p.code)? {
        Secret::Code(code) => {
            let (state, msg_a) = ViewerAuth::start(code.as_bytes(), cb);
            write_frame(
                &mut tx,
                &Control::AuthStart {
                    method: AuthMethod::OneTimeCode,
                    msg: msg_a,
                },
                MAX_CONTROL,
            )
            .await
            .map_err(|e| proto(e.into()))?;
            match recv(&mut rx).await.map_err(proto)? {
                Control::AuthChallenge { msg, confirm } => {
                    let mine = state
                        .finish(&msg, &confirm)
                        .map_err(|_| ConnectError::AuthFailed)?;
                    write_frame(
                        &mut tx,
                        &Control::AuthConfirm { confirm: mine },
                        MAX_CONTROL,
                    )
                    .await
                    .map_err(|e| proto(e.into()))?;
                }
                Control::AuthDenied { reason } => return Err(denied(reason)),
                other => return Err(proto(anyhow!("unexpected {other:?}"))),
            }
        }
        Secret::Password(pw) => {
            let (state, ke1) =
                ViewerPassword::start(pw.as_bytes(), cb).map_err(|_| ConnectError::AuthFailed)?;
            write_frame(
                &mut tx,
                &Control::AuthStart {
                    method: AuthMethod::Password,
                    msg: ke1,
                },
                MAX_CONTROL,
            )
            .await
            .map_err(|e| proto(e.into()))?;
            match recv(&mut rx).await.map_err(proto)? {
                Control::AuthPasswordChallenge { msg } => {
                    // Argon2 runs here; keep it off the async workers.
                    let ke3 = tokio::task::spawn_blocking(move || state.finish(&msg))
                        .await
                        .map_err(|e| proto(e.into()))?
                        .map_err(|_| ConnectError::AuthFailed)?;
                    write_frame(
                        &mut tx,
                        &Control::AuthPasswordFinish { msg: ke3 },
                        MAX_CONTROL,
                    )
                    .await
                    .map_err(|e| proto(e.into()))?;
                }
                Control::AuthDenied { reason } => return Err(denied(reason)),
                other => return Err(proto(anyhow!("unexpected {other:?}"))),
            }
        }
        Secret::None => {
            write_frame(
                &mut tx,
                &Control::AuthStart {
                    method: AuthMethod::TrustedKey,
                    msg: Vec::new(),
                },
                MAX_CONTROL,
            )
            .await
            .map_err(|e| proto(e.into()))?;
        }
    }
    // Consent may take a while on the host side.
    let ok = tokio::time::timeout(Duration::from_secs(90), recv(&mut rx))
        .await
        .map_err(|_| ConnectError::Denied(DenyReason::RejectedByUser))?
        .map_err(proto)?;
    let (permissions, host, monitors) = match ok {
        Control::AuthOk {
            permissions,
            host,
            monitors,
        } => (permissions, host, monitors),
        Control::AuthDenied { reason } => return Err(denied(reason)),
        other => return Err(proto(anyhow!("unexpected {other:?}"))),
    };

    let input = if permissions.control {
        let (s, _r) = conn
            .open_bi()
            .await
            .map_err(|e| ConnectError::Network(e.into()))?;
        Some(s)
    } else {
        None
    };

    let frame = Arc::new(Mutex::new(FrameSlot::default()));
    let closed = Arc::new(Mutex::new(None));
    let wake_results: Arc<Mutex<Vec<(nexus_proto::wol::MacAddr, bool)>>> = Arc::default();
    let clipboard: ClipSlot = Arc::default();
    let (cmd, cmd_rx) = mpsc::unbounded_channel();

    tokio::spawn(command_loop(conn.clone(), tx, input, cmd_rx));
    tokio::spawn(control_reader(
        rx,
        closed.clone(),
        wake_results.clone(),
        clipboard.clone(),
    ));
    tokio::spawn(video_receiver(
        conn.clone(),
        frame.clone(),
        on_frame.clone(),
        cmd.clone(),
    ));
    {
        let (c, closed, on_frame) = (conn.clone(), closed.clone(), on_frame);
        tokio::spawn(async move {
            let e = c.closed().await;
            closed
                .lock()
                .unwrap()
                .get_or_insert_with(|| format!("connection closed: {e}"));
            on_frame();
        });
    }

    Ok(ViewerSession {
        host_key,
        host,
        monitors,
        permissions,
        path,
        remote_addr,
        frame,
        closed,
        wake_results,
        clipboard,
        cmd,
        conn,
    })
}

async fn command_loop(
    conn: Connection,
    mut ctl: SendStream,
    mut input: Option<SendStream>,
    mut rx: mpsc::UnboundedReceiver<ViewerCmd>,
) {
    let seq = AtomicU32::new(0);
    while let Some(c) = rx.recv().await {
        let r: Result<()> = async {
            match c {
                ViewerCmd::Input(ev) => {
                    if let Some(s) = input.as_mut() {
                        write_frame(s, &ev, MAX_INPUT).await?;
                    }
                }
                ViewerCmd::MouseMove { x, y } => {
                    if input.is_some() {
                        let seq = seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                        let _ = conn.send_datagram(
                            encode_datagram(&Datagram::MouseMove { seq, x, y })?.into(),
                        );
                    }
                }
                ViewerCmd::Control(m) => write_frame(&mut ctl, &m, MAX_CONTROL).await?,
                ViewerCmd::Disconnect => {
                    let _ = write_frame(
                        &mut ctl,
                        &Control::Disconnect {
                            reason: "bye".into(),
                        },
                        MAX_CONTROL,
                    )
                    .await;
                    let _ = ctl.finish();
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    conn.close(0u32.into(), b"bye");
                    return Err(anyhow!("disconnected"));
                }
            }
            Ok(())
        }
        .await;
        if r.is_err() {
            break;
        }
    }
}

async fn control_reader(
    mut rx: RecvStream,
    closed: Arc<Mutex<Option<String>>>,
    wake_results: Arc<Mutex<Vec<(nexus_proto::wol::MacAddr, bool)>>>,
    clipboard: ClipSlot,
) {
    loop {
        match read_frame::<Control, _>(&mut rx, MAX_CONTROL).await {
            Ok(Some(Control::Disconnect { reason })) => {
                closed.lock().unwrap().get_or_insert(reason);
                return;
            }
            Ok(Some(Control::WakeResult { mac, sent })) => {
                tracing::info!("wake {mac}: sent={sent}");
                wake_results.lock().unwrap().push((mac, sent));
            }
            Ok(Some(Control::Clipboard { text })) => {
                if let Some(c) = &*clipboard.lock().unwrap() {
                    c.set(text);
                }
            }
            Ok(Some(other)) => tracing::debug!("host: {other:?}"),
            Ok(None) | Err(_) => return,
        }
    }
}

struct Packet {
    gop: u32,
    frame: VideoFrame,
}

async fn video_receiver(
    conn: Connection,
    slot: Arc<Mutex<FrameSlot>>,
    on_frame: Arc<dyn Fn() + Send + Sync>,
    cmd: mpsc::UnboundedSender<ViewerCmd>,
) {
    let (dtx, drx) = std::sync::mpsc::channel::<Packet>();
    let latest_gop = Arc::new(AtomicU32::new(0));

    // Decoder thread (OpenH264 is synchronous and not Send-friendly).
    {
        let latest = latest_gop.clone();
        std::thread::Builder::new()
            .name("decoder".into())
            .spawn(move || {
                let mut dec = match VideoDecoder::new() {
                    Ok(d) => d,
                    Err(e) => return tracing::error!("{e:#}"),
                };
                let mut cur_gop = 0;
                let mut waiting_key = true;
                while let Ok(p) = drx.recv() {
                    if p.gop < latest.load(Ordering::Relaxed) {
                        continue; // superseded GOP
                    }
                    if p.gop != cur_gop {
                        cur_gop = p.gop;
                        waiting_key = true;
                    }
                    if waiting_key && !p.frame.keyframe {
                        continue;
                    }
                    waiting_key = false;
                    match dec.decode(&p.frame.data) {
                        Ok(Some(f)) => {
                            let mut s = slot.lock().unwrap();
                            s.frame = Some(f);
                            s.generation += 1;
                            drop(s);
                            on_frame();
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::warn!("decode error: {e:#}; requesting keyframe");
                            waiting_key = true;
                            let _ = cmd.send(ViewerCmd::Control(Control::RequestKeyframe));
                        }
                    }
                }
            })
            .expect("spawning decoder thread");
    }

    while let Ok(mut st) = conn.accept_uni().await {
        let (dtx, latest) = (dtx.clone(), latest_gop.clone());
        tokio::spawn(async move {
            let Ok(Some(UniHeader::Video { gop, .. })) =
                read_frame::<UniHeader, _>(&mut st, MAX_CONTROL).await
            else {
                return;
            };
            if gop < latest.load(Ordering::Relaxed) {
                let _ = st.stop(0u32.into());
                return;
            }
            latest.fetch_max(gop, Ordering::Relaxed);
            while let Ok(Some(frame)) = read_frame::<VideoFrame, _>(&mut st, MAX_VIDEO).await {
                if gop < latest.load(Ordering::Relaxed) {
                    let _ = st.stop(0u32.into());
                    return;
                }
                if dtx.send(Packet { gop, frame }).is_err() {
                    return;
                }
            }
        });
    }
}

/// Why a remote wake-up failed.
#[derive(Debug, thiserror::Error)]
pub enum WakeError {
    #[error("{0}")]
    Connect(#[from] ConnectError),
    #[error(
        "that computer is not allowed to wake others (grant \"wake\" in its Security settings)"
    )]
    NotAllowed,
    #[error("the computer did not answer")]
    NoReply,
}

/// Ask `relay` — a Nexus host in the *target's* LAN — to broadcast a
/// Wake-on-LAN packet for every MAC in `macs`, then disconnect. Authenticates
/// exactly like a normal session (usually as a trusted device, no secret).
pub async fn wake_via(
    node: &Arc<Node>,
    p: ConnectParams,
    macs: &[nexus_proto::wol::MacAddr],
    secure_on: Option<[u8; 6]>,
) -> Result<(), WakeError> {
    let s = connect(node, p, Arc::new(|| {})).await?;
    if !s.permissions.wake {
        return Err(WakeError::NotAllowed);
    }
    for mac in macs {
        s.send(ViewerCmd::Control(Control::WakeRequest {
            mac: *mac,
            secure_on,
        }));
    }
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let results = s.wake_results.lock().unwrap().clone();
        if results.iter().any(|(_, ok)| !ok) {
            return Err(WakeError::NotAllowed);
        }
        if macs.iter().all(|m| results.iter().any(|(r, _)| r == m)) {
            return Ok(());
        }
        if s.is_closed() {
            break;
        }
    }
    Err(WakeError::NoReply)
}

async fn establish(
    node: &Arc<Node>,
    route: &Route,
    pinned: Option<Fingerprint>,
) -> Result<(Connection, PathKind), ConnectError> {
    let (rdv, target, force_relay) = match route {
        Route::Direct(addr) => {
            let c = node
                .connect_peer(*addr, pinned)
                .await
                .map_err(ConnectError::Network)?;
            return Ok((c, PathKind::Direct));
        }
        Route::Server {
            rdv,
            target,
            force_relay,
        } => (rdv, *target, *force_relay),
    };
    let rv = rdv.request(target).await.map_err(|code| {
        ConnectError::Server(match code {
            ErrorCode::Offline => format!("{target} is offline"),
            ErrorCode::NotFound => format!("{target} is not registered on this server"),
            ErrorCode::RateLimited => "too many connection attempts, try again later".into(),
            ErrorCode::Unauthorized => "not authorized on this server".into(),
            c => format!("server could not connect you ({c:?})"),
        })
    })?;
    let server_fp = rv.peer_key.fingerprint();
    if let Some(p) = pinned
        && p != server_fp
    {
        return Err(ConnectError::KeyChanged);
    }
    // The server's key is only a hint; PAKE still authenticates the host.
    let expected = Some(server_fp);
    let candidates: Vec<SocketAddr> = rv
        .peer_addrs
        .iter()
        .copied()
        .filter(|a| a.is_ipv4())
        .take(8)
        .collect();

    // Bind on the relay in the background right away; it is cheap and makes
    // the fallback instant.
    let relay = {
        let (node, token, addr) = (node.clone(), rv.token, rv.relay_addr);
        AbortOnDrop(tokio::spawn(async move {
            bind_relay(
                &node,
                token,
                RelayRole::Viewer,
                addr,
                Duration::from_secs(15),
            )
            .await
        }))
    };

    if !force_relay && !candidates.is_empty() {
        let _punching = AbortOnDrop(tokio::spawn(punch(
            node.clone(),
            rv.token,
            candidates.clone(),
            Duration::from_secs(5),
        )));
        if let Some(c) = race_direct(node, &candidates, expected, Duration::from_secs(4)).await {
            tracing::info!("direct connection to {target} via {}", c.remote_address());
            return Ok((c, PathKind::Direct));
        }
        tracing::info!("no direct path to {target}; falling back to relay");
    }
    match relay.join().await {
        Some(Ok(())) => {}
        Some(Err(e)) => return Err(ConnectError::Network(e)),
        None => return Err(ConnectError::Network(anyhow!("relay task failed"))),
    }
    let c = node
        .connect_peer(rv.relay_addr, expected)
        .await
        .map_err(ConnectError::Network)?;
    tracing::info!("relayed connection to {target} via {}", rv.relay_addr);
    Ok((c, PathKind::Relay))
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> AbortOnDrop<T> {
    async fn join(mut self) -> Option<T> {
        (&mut self.0).await.ok()
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Try all candidates in parallel; first successful handshake wins and the
/// rest are abandoned.
async fn race_direct(
    node: &Arc<Node>,
    addrs: &[SocketAddr],
    expected: Option<Fingerprint>,
    timeout: Duration,
) -> Option<Connection> {
    let mut set = tokio::task::JoinSet::new();
    for &a in addrs {
        let node = node.clone();
        set.spawn(async move { node.dial(a, nexus_proto::ALPN_P2P, expected, timeout).await });
    }
    while let Some(r) = set.join_next().await {
        match r {
            Ok(Ok(c)) => return Some(c), // JoinSet drop aborts the others
            Ok(Err(e)) => tracing::debug!("direct attempt failed: {e:#}"),
            Err(_) => {}
        }
    }
    None
}
