//! Host side: accept, authenticate, ask for consent, then stream the screen
//! and apply input.

use crate::lockout::Lockout;
use crate::media::{InjectCmd, MediaFactory, Pipeline, TaggedFrame, rect_of, spawn_injector};
use crate::node::Node;
use crate::tls;
use anyhow::{Context, Result, anyhow, bail};
use nexus_proto::auth::{ChannelBinding, HostAuth};
use nexus_proto::frame::{
    MAX_CONTROL, MAX_INPUT, MAX_VIDEO, decode_datagram, encode_datagram, read_frame, write_frame,
};
use nexus_proto::identity::Fingerprint;
use nexus_proto::p2p::*;
use quinn::{Connection, RecvStream, SendStream};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc, oneshot};
use zeroize::Zeroizing;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq)]
pub struct PeerSummary {
    pub name: String,
    pub fingerprint: Fingerprint,
    pub addr: SocketAddr,
}

/// The host user must decide; drop it to reject.
pub struct ConsentRequest {
    pub peer: PeerSummary,
    reply: oneshot::Sender<Option<Permissions>>,
}

impl ConsentRequest {
    pub fn allow(self, permissions: Permissions) {
        let _ = self.reply.send(Some(permissions));
    }
    pub fn deny(self) {
        let _ = self.reply.send(None);
    }
}

pub enum HostEvent {
    Consent(ConsentRequest),
    SessionStarted {
        peer: PeerSummary,
        permissions: Permissions,
    },
    SessionEnded {
        peer: PeerSummary,
        reason: String,
    },
    AuthFailed {
        addr: SocketAddr,
        locked_for: Option<Duration>,
    },
}

/// Policy for incoming sessions.
#[derive(Clone)]
pub struct HostPolicy {
    pub name: String,
    /// Ask the local user before every session. If false, the session gets
    /// `auto_permissions` (only for tests / future unattended mode).
    pub require_consent: bool,
    pub auto_permissions: Permissions,
}

struct Shared {
    node: Arc<Node>,
    policy: HostPolicy,
    media: MediaFactory,
    code: Mutex<Zeroizing<String>>,
    enabled: AtomicBool,
    busy: AtomicBool,
    lockout: Mutex<Lockout>,
    kick: Notify,
    events: mpsc::UnboundedSender<HostEvent>,
}

#[derive(Clone)]
pub struct HostHandle(Arc<Shared>);

impl HostHandle {
    /// Current one-time code, canonical form (display with
    /// `nexus_proto::code::display`).
    pub fn code(&self) -> Zeroizing<String> {
        self.0.code.lock().unwrap().clone()
    }
    pub fn regenerate_code(&self) {
        *self.0.code.lock().unwrap() = nexus_proto::code::generate();
    }
    pub fn set_enabled(&self, on: bool) {
        self.0.enabled.store(on, Ordering::Relaxed);
    }
    pub fn is_enabled(&self) -> bool {
        self.0.enabled.load(Ordering::Relaxed)
    }
    /// Terminate the active session, if any.
    pub fn disconnect_active(&self) {
        self.0.kick.notify_waiters();
    }
    #[doc(hidden)]
    pub fn set_code_for_tests(&self, code: &str) {
        *self.0.code.lock().unwrap() = Zeroizing::new(code.to_string());
    }
}

pub fn start_host(
    node: Arc<Node>,
    policy: HostPolicy,
    media: MediaFactory,
    enabled: bool,
) -> (HostHandle, mpsc::UnboundedReceiver<HostEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        node,
        policy,
        media,
        code: Mutex::new(nexus_proto::code::generate()),
        enabled: AtomicBool::new(enabled),
        busy: AtomicBool::new(false),
        lockout: Mutex::default(),
        kick: Notify::new(),
        events: tx,
    });
    let s = shared.clone();
    tokio::spawn(async move {
        while let Some(incoming) = s.node.endpoint.accept().await {
            if !s.enabled.load(Ordering::Relaxed) {
                incoming.refuse();
                continue;
            }
            let s = s.clone();
            tokio::spawn(async move {
                let addr = incoming.remote_address();
                match incoming.await {
                    Ok(conn) => {
                        if let Err(e) = handle(s, conn).await {
                            tracing::info!("session from {addr} ended: {e:#}");
                        }
                    }
                    Err(e) => tracing::debug!("incoming handshake from {addr} failed: {e}"),
                }
            });
        }
    });
    (HostHandle(shared), rx)
}

async fn send(s: &mut SendStream, m: &Control) -> Result<()> {
    write_frame(s, m, MAX_CONTROL).await?;
    Ok(())
}

async fn recv(r: &mut RecvStream) -> Result<Control> {
    read_frame(r, MAX_CONTROL)
        .await?
        .ok_or_else(|| anyhow!("control stream closed"))
}

async fn deny(s: &mut SendStream, conn: &Connection, reason: DenyReason) -> Result<()> {
    let _ = send(
        s,
        &Control::AuthDenied {
            reason: reason.clone(),
        },
    )
    .await;
    let _ = s.finish();
    // Give the frame a moment to leave before closing.
    let _ = tokio::time::timeout(Duration::from_millis(500), s.stopped()).await;
    conn.close(1u32.into(), b"denied");
    bail!("denied: {reason:?}")
}

async fn handle(s: Arc<Shared>, conn: Connection) -> Result<()> {
    let addr = conn.remote_address();
    let viewer_key = tls::peer_key(&conn)?;
    let (mut tx, mut rx) = tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.accept_bi()).await??;

    let (viewer_name, method, msg_a) = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let Control::Hello {
            proto,
            role: Role::Viewer,
            name,
        } = recv(&mut rx).await?
        else {
            bail!("expected viewer Hello");
        };
        send(
            &mut tx,
            &Control::Hello {
                proto: nexus_proto::PROTO_VERSION,
                role: Role::Host,
                name: s.policy.name.clone(),
            },
        )
        .await?;
        if proto != nexus_proto::PROTO_VERSION {
            bail!("protocol version mismatch ({proto})");
        }
        let Control::AuthStart { method, msg } = recv(&mut rx).await? else {
            bail!("expected AuthStart")
        };
        Ok((name, method, msg))
    })
    .await??;

    let peer = PeerSummary {
        name: sanitize_name(&viewer_name),
        fingerprint: viewer_key.fingerprint(),
        addr,
    };

    let locked = s.lockout.lock().unwrap().check(Instant::now());
    if let Some(left) = locked {
        return deny(
            &mut tx,
            &conn,
            DenyReason::Locked {
                retry_after_secs: left.as_secs() as u32 + 1,
            },
        )
        .await;
    }

    // ---- authentication ----
    match method {
        AuthMethod::OneTimeCode => {
            let cb = ChannelBinding {
                exporter: tls::exporter(&conn)?,
                host_fp: s.node.identity.fingerprint(),
                viewer_fp: viewer_key.fingerprint(),
            };
            let code = s.code.lock().unwrap().clone();
            let verified = async {
                let (state, msg_b, confirm) = HostAuth::respond(code.as_bytes(), cb, &msg_a)?;
                send(
                    &mut tx,
                    &Control::AuthChallenge {
                        msg: msg_b,
                        confirm,
                    },
                )
                .await?;
                let Control::AuthConfirm { confirm } =
                    tokio::time::timeout(HANDSHAKE_TIMEOUT, recv(&mut rx)).await??
                else {
                    bail!("expected AuthConfirm");
                };
                state.verify(&confirm)?;
                anyhow::Ok(())
            }
            .await;
            if let Err(e) = verified {
                let locked_for = s.lockout.lock().unwrap().fail(Instant::now());
                let _ = s.events.send(HostEvent::AuthFailed { addr, locked_for });
                tracing::warn!("authentication from {addr} failed: {e:#}");
                return deny(&mut tx, &conn, DenyReason::BadCredentials).await;
            }
            s.lockout.lock().unwrap().succeed();
            // One-time means one time.
            *s.code.lock().unwrap() = nexus_proto::code::generate();
        }
        AuthMethod::Password | AuthMethod::TrustedKey => {
            return deny(&mut tx, &conn, DenyReason::MethodDisabled).await;
        }
    }

    // ---- consent ----
    if s.busy.swap(true, Ordering::AcqRel) {
        return deny(&mut tx, &conn, DenyReason::Busy).await;
    }
    let _busy = scopeguard(&s.busy);

    let permissions = if s.policy.require_consent {
        let (reply, wait) = oneshot::channel();
        let _ = s.events.send(HostEvent::Consent(ConsentRequest {
            peer: peer.clone(),
            reply,
        }));
        match tokio::time::timeout(CONSENT_TIMEOUT, wait).await {
            Ok(Ok(Some(p))) => p,
            _ => return deny(&mut tx, &conn, DenyReason::RejectedByUser).await,
        }
    } else {
        s.policy.auto_permissions
    };

    let monitors: Vec<MonitorInfo> = (s.media.displays)()
        .context("enumerating displays")?
        .iter()
        .map(|d| MonitorInfo {
            index: d.index,
            name: d.name.clone(),
            width: d.width,
            height: d.height,
            primary: d.primary,
        })
        .collect();
    let host = HostInfo {
        name: s.policy.name.clone(),
        os: std::env::consts::OS.to_string(),
        macs: crate::wol::local_macs(),
    };
    send(
        &mut tx,
        &Control::AuthOk {
            permissions,
            host,
            monitors,
        },
    )
    .await?;
    let _ = s.events.send(HostEvent::SessionStarted {
        peer: peer.clone(),
        permissions,
    });
    tracing::info!("session started with {} ({})", peer.name, peer.fingerprint);

    let reason = run_session(&s, &conn, tx, rx, permissions).await;
    let reason = match reason {
        Ok(r) => r,
        Err(e) => format!("{e:#}"),
    };
    conn.close(0u32.into(), b"bye");
    let _ = s.events.send(HostEvent::SessionEnded { peer, reason });
    Ok(())
}

struct BusyGuard<'a>(&'a AtomicBool);
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
fn scopeguard(b: &AtomicBool) -> BusyGuard<'_> {
    BusyGuard(b)
}

fn sanitize_name(n: &str) -> String {
    n.chars().filter(|c| !c.is_control()).take(64).collect()
}

async fn run_session(
    s: &Arc<Shared>,
    conn: &Connection,
    mut ctl_tx: SendStream,
    mut ctl_rx: RecvStream,
    permissions: Permissions,
) -> Result<String> {
    let displays = (s.media.displays)()?;
    let mut monitor: u8 = 0;
    let target = displays.first().map(rect_of).unwrap_or(nexus_input::Rect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    });

    let epoch = Instant::now();
    let keyframe = Arc::new(AtomicBool::new(true));
    let (frames_tx, frames_rx) = mpsc::channel::<TaggedFrame>(4);
    let mut pipeline = permissions.view.then(|| {
        Pipeline::start(
            &s.media,
            monitor,
            keyframe.clone(),
            frames_tx.clone(),
            epoch,
        )
    });
    let video = tokio::spawn(video_sender(conn.clone(), frames_rx, keyframe.clone()));

    // Input: stream for keys/buttons, datagrams for motion.
    let inject = permissions
        .control
        .then(|| spawn_injector(&s.media, target));
    let mut tasks = Vec::new();
    if let Some(inj) = inject.clone() {
        let c = conn.clone();
        tasks.push(tokio::spawn(async move {
            let Ok((_unused, mut r)) = c.accept_bi().await else {
                return;
            };
            while let Ok(Some(ev)) = read_frame::<Input, _>(&mut r, MAX_INPUT).await {
                if inj.send(InjectCmd::Event(ev)).is_err() {
                    break;
                }
            }
        }));
    }
    {
        let c = conn.clone();
        let inj = inject.clone();
        tasks.push(tokio::spawn(async move {
            let last_seq = AtomicU32::new(0);
            while let Ok(d) = c.read_datagram().await {
                match decode_datagram::<Datagram>(&d) {
                    Ok(Datagram::MouseMove { seq, x, y }) => {
                        // Drop reordered motion (wrapping comparison).
                        let prev = last_seq.load(Ordering::Relaxed);
                        if seq.wrapping_sub(prev) as i32 <= 0 && prev != 0 {
                            continue;
                        }
                        last_seq.store(seq, Ordering::Relaxed);
                        if let Some(i) = &inj {
                            let _ = i.send(InjectCmd::Event(Input::MoveAbs { x, y }));
                        }
                    }
                    Ok(Datagram::Ping { t_us }) => {
                        if let Ok(b) = encode_datagram(&Datagram::Pong { t_us }) {
                            let _ = c.send_datagram(b.into());
                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::debug!("bad datagram: {e}"),
                }
            }
        }));
    }

    let reason = loop {
        tokio::select! {
            _ = s.kick.notified() => {
                let _ = send(&mut ctl_tx, &Control::Disconnect { reason: "host ended the session".into() }).await;
                break "disconnected by host".to_string();
            }
            r = conn.closed() => break format!("connection closed: {r}"),
            msg = read_frame::<Control, _>(&mut ctl_rx, MAX_CONTROL) => match msg {
                Ok(Some(Control::RequestKeyframe)) => keyframe.store(true, Ordering::Relaxed),
                Ok(Some(Control::SelectMonitor { index })) => {
                    if let Some(d) = displays.iter().find(|d| d.index == index) {
                        monitor = index;
                        if let Some(i) = &inject {
                            let _ = i.send(InjectCmd::SetTarget(rect_of(d)));
                        }
                        if permissions.view {
                            drop(pipeline.take()); // stop old thread first
                            pipeline = Some(Pipeline::start(&s.media, monitor, keyframe.clone(), frames_tx.clone(), epoch));
                        }
                    }
                }
                Ok(Some(Control::WakeRequest { mac, secure_on })) => {
                    let sent = permissions.wake && crate::wol::send_magic(mac, secure_on).is_ok();
                    send(&mut ctl_tx, &Control::WakeResult { mac, sent }).await?;
                }
                Ok(Some(Control::Disconnect { reason })) => break format!("viewer disconnected: {}", sanitize_name(&reason)),
                Ok(Some(other)) => tracing::debug!("ignoring {other:?}"),
                Ok(None) => break "viewer closed the session".to_string(),
                Err(e) => break format!("control stream error: {e}"),
            }
        }
    };

    drop(pipeline);
    video.abort();
    for t in tasks {
        t.abort();
    }
    Ok(reason)
}

/// One QUIC uni stream per GOP; a new keyframe resets the previous stream so
/// stale frames are never delivered.
async fn video_sender(
    conn: Connection,
    mut rx: mpsc::Receiver<TaggedFrame>,
    keyframe: Arc<AtomicBool>,
) {
    let mut gop = 0u32;
    let mut seq = 0u32;
    let mut cur: Option<SendStream> = None;
    while let Some(TaggedFrame {
        monitor,
        frame,
        pts_us,
    }) = rx.recv().await
    {
        if frame.keyframe {
            if let Some(mut old) = cur.take() {
                let _ = old.reset(0u32.into());
            }
            gop = gop.wrapping_add(1);
            let Ok(mut st) = conn.open_uni().await else {
                return;
            };
            let hdr = UniHeader::Video {
                gop,
                monitor,
                codec: Codec::H264,
                width: frame.width,
                height: frame.height,
            };
            if write_frame(&mut st, &hdr, MAX_CONTROL).await.is_err() {
                keyframe.store(true, Ordering::Relaxed);
                continue;
            }
            cur = Some(st);
        }
        let Some(st) = cur.as_mut() else { continue };
        seq = seq.wrapping_add(1);
        let vf = VideoFrame {
            seq,
            pts_us,
            keyframe: frame.keyframe,
            data: frame.data,
        };
        if write_frame(st, &vf, MAX_VIDEO).await.is_err() {
            cur = None;
            keyframe.store(true, Ordering::Relaxed);
        }
    }
}
