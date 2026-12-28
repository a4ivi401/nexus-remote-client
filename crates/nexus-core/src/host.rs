//! Host side: accept, authenticate, decide (consent / trusted device /
//! unattended password), then stream the screen and apply input.

use crate::audit::{AuditEvent, AuditLog};
use crate::clipboard::ClipboardSync;
use crate::lockout::Lockout;
use crate::media::{InjectCmd, MediaFactory, Pipeline, TaggedFrame, rect_of, spawn_injector};
use crate::node::Node;
use crate::rate::{RateController, VideoControl, send_window};
use crate::tls;
use anyhow::{Context, Result, anyhow, bail};
use nexus_proto::auth::{ChannelBinding, HostAuth};
use nexus_proto::frame::{
    MAX_CONTROL, MAX_INPUT, MAX_VIDEO, decode_datagram, encode_datagram, read_frame, write_frame,
};
use nexus_proto::identity::Fingerprint;
use nexus_proto::p2p::*;
use nexus_proto::password::{HostPassword, PasswordRecord};
use quinn::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, mpsc, oneshot};
use zeroize::Zeroizing;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);
/// At most this many Wake-on-LAN requests per window, per host.
const WAKE_LIMIT: usize = 10;
const WAKE_WINDOW: Duration = Duration::from_secs(300);

/// Sends a magic packet into the host's LAN. Returns packets sent.
pub type WakeSender =
    dyn Fn(nexus_proto::wol::MacAddr, Option<[u8; 6]>) -> Result<usize> + Send + Sync;

#[derive(Clone, Debug, PartialEq)]
pub struct PeerSummary {
    pub name: String,
    pub fingerprint: Fingerprint,
    pub addr: SocketAddr,
}

/// A viewer key the host user chose to trust.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrustedDevice {
    /// Hex fingerprint.
    pub fingerprint: String,
    pub name: String,
    /// Unix seconds.
    pub added: u64,
    /// Still ask the local user before each session (default: yes).
    pub ask_consent: bool,
    /// Require the unattended password in addition to the key (2FA).
    pub require_password: bool,
    pub permissions: Permissions,
}

/// Host security settings. Owned by the host at runtime; the app persists
/// them (password record in the key store, the rest in config).
#[derive(Default)]
pub struct HostSecurity {
    pub password: Option<PasswordRecord>,
    /// Accept password logins without asking anyone.
    pub unattended: bool,
    pub unattended_permissions: Permissions,
    pub trusted: Vec<TrustedDevice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Code,
    Password,
    TrustedKey,
}

/// The host user must decide; dropping it rejects.
pub struct ConsentRequest {
    pub peer: PeerSummary,
    pub via: Via,
    /// Already trusted (so "remember this device" is moot).
    pub trusted: bool,
    reply: oneshot::Sender<Option<(Permissions, bool)>>,
}

impl ConsentRequest {
    pub fn allow(self, permissions: Permissions) {
        let _ = self.reply.send(Some((permissions, false)));
    }
    /// Allow and remember the device: next time no code is needed (the host
    /// is still asked, until the user turns that off for this device).
    pub fn allow_and_trust(self, permissions: Permissions) {
        let _ = self.reply.send(Some((permissions, true)));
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
        via: Via,
    },
    SessionEnded {
        peer: PeerSummary,
        reason: String,
    },
    AuthFailed {
        addr: SocketAddr,
        locked_for: Option<Duration>,
    },
    /// The trusted-device list changed (persist it).
    TrustedChanged,
}

/// Policy for incoming sessions.
#[derive(Clone)]
pub struct HostPolicy {
    pub name: String,
    /// Ask the local user before sessions opened with a one-time code. If
    /// false they get `auto_permissions` (tests, headless `--yes`).
    pub require_consent: bool,
    pub auto_permissions: Permissions,
    pub audit: Option<Arc<AuditLog>>,
}

impl HostPolicy {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            require_consent: true,
            auto_permissions: Permissions::default(),
            audit: None,
        }
    }
}

struct Shared {
    node: Arc<Node>,
    policy: HostPolicy,
    media: MediaFactory,
    code: Mutex<Zeroizing<String>>,
    security: RwLock<HostSecurity>,
    enabled: AtomicBool,
    busy: AtomicBool,
    lockout: Mutex<Lockout>,
    wake_log: Mutex<Vec<Instant>>,
    wake_sender: Mutex<Arc<WakeSender>>,
    kick: Notify,
    events: mpsc::UnboundedSender<HostEvent>,
}

impl Shared {
    fn audit(&self, ev: AuditEvent, peer: &PeerSummary, detail: &str) {
        if let Some(a) = &self.policy.audit {
            a.record(
                ev,
                &peer.name,
                &peer.fingerprint.to_hex(),
                &peer.addr.to_string(),
                detail,
            );
        }
    }
}

#[derive(Clone)]
pub struct HostHandle(Arc<Shared>);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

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

    /// Set (or clear) the unattended-access password. Returns the record to
    /// persist in the key store.
    pub fn set_password(&self, password: Option<&str>) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let rec = match password {
            Some(p) => {
                anyhow::ensure!(
                    p.chars().count() >= nexus_proto::password::MIN_PASSWORD_LEN,
                    "the password must have at least {} characters",
                    nexus_proto::password::MIN_PASSWORD_LEN
                );
                Some(PasswordRecord::create(p.as_bytes()).map_err(|e| anyhow!("{e}"))?)
            }
            None => None,
        };
        let bytes = rec.as_ref().map(|r| r.to_bytes());
        self.0.security.write().unwrap().password = rec;
        if let Some(a) = &self.0.policy.audit {
            a.record(
                AuditEvent::PasswordChanged,
                "local user",
                "",
                "",
                if bytes.is_some() { "set" } else { "removed" },
            );
        }
        Ok(bytes)
    }

    /// Load a persisted password record.
    pub fn load_password_record(&self, bytes: &[u8]) -> Result<()> {
        let r =
            PasswordRecord::from_bytes(bytes).ok_or_else(|| anyhow!("corrupt password record"))?;
        self.0.security.write().unwrap().password = Some(r);
        Ok(())
    }

    pub fn has_password(&self) -> bool {
        self.0.security.read().unwrap().password.is_some()
    }

    pub fn set_unattended(&self, on: bool, permissions: Permissions) {
        let mut s = self.0.security.write().unwrap();
        s.unattended = on;
        s.unattended_permissions = permissions;
    }

    pub fn unattended(&self) -> (bool, Permissions) {
        let s = self.0.security.read().unwrap();
        (s.unattended, s.unattended_permissions)
    }

    pub fn trusted(&self) -> Vec<TrustedDevice> {
        self.0.security.read().unwrap().trusted.clone()
    }

    pub fn set_trusted(&self, list: Vec<TrustedDevice>) {
        self.0.security.write().unwrap().trusted = list;
    }

    /// Update one trusted device's flags.
    pub fn update_trusted(&self, d: TrustedDevice) {
        let mut s = self.0.security.write().unwrap();
        if let Some(e) = s
            .trusted
            .iter_mut()
            .find(|e| e.fingerprint == d.fingerprint)
        {
            *e = d;
        }
    }

    pub fn untrust(&self, fingerprint_hex: &str) {
        let removed = {
            let mut s = self.0.security.write().unwrap();
            let before = s.trusted.len();
            s.trusted.retain(|d| d.fingerprint != fingerprint_hex);
            before != s.trusted.len()
        };
        if removed && let Some(a) = &self.0.policy.audit {
            a.record(
                AuditEvent::DeviceRemoved,
                "",
                fingerprint_hex,
                "",
                "removed by local user",
            );
        }
    }

    /// Replace how magic packets are sent (tests).
    #[doc(hidden)]
    pub fn set_wake_sender(&self, f: Arc<WakeSender>) {
        *self.0.wake_sender.lock().unwrap() = f;
    }

    pub fn audit(&self) -> Option<Arc<AuditLog>> {
        self.0.policy.audit.clone()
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
        security: RwLock::default(),
        enabled: AtomicBool::new(enabled),
        busy: AtomicBool::new(false),
        lockout: Mutex::default(),
        wake_log: Mutex::default(),
        wake_sender: Mutex::new(Arc::new(crate::wol::send_magic)),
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
    let fp_hex = peer.fingerprint.to_hex();

    let locked = s.lockout.lock().unwrap().check(Instant::now());
    if let Some(left) = locked {
        s.audit(AuditEvent::Locked, &peer, "attempt while locked out");
        return deny(
            &mut tx,
            &conn,
            DenyReason::Locked {
                retry_after_secs: left.as_secs() as u32 + 1,
            },
        )
        .await;
    }

    let cb = ChannelBinding {
        exporter: tls::exporter(&conn)?,
        host_fp: s.node.identity.fingerprint(),
        viewer_fp: viewer_key.fingerprint(),
    };
    let trusted_entry = || {
        s.security
            .read()
            .unwrap()
            .trusted
            .iter()
            .find(|d| d.fingerprint == fp_hex)
            .cloned()
    };

    // ---- authentication ----
    let verified: Result<()> = match method {
        AuthMethod::OneTimeCode => {
            let code = s.code.lock().unwrap().clone();
            async {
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
                Ok(())
            }
            .await
        }
        AuthMethod::Password => {
            let started = {
                let sec = s.security.read().unwrap();
                match &sec.password {
                    Some(rec)
                        if sec.unattended
                            || trusted_entry().is_some_and(|d| d.require_password) =>
                    {
                        Some(HostPassword::respond(rec, &cb, &msg_a))
                    }
                    _ => None,
                }
            };
            let Some(started) = started else {
                s.audit(AuditEvent::Denied, &peer, "password login is disabled");
                return deny(&mut tx, &conn, DenyReason::MethodDisabled).await;
            };
            async {
                let (state, ke2) = started?;
                send(&mut tx, &Control::AuthPasswordChallenge { msg: ke2 }).await?;
                let Control::AuthPasswordFinish { msg } =
                    tokio::time::timeout(HANDSHAKE_TIMEOUT, recv(&mut rx)).await??
                else {
                    bail!("expected AuthPasswordFinish");
                };
                state.verify(&msg)?;
                Ok(())
            }
            .await
        }
        AuthMethod::TrustedKey => match trusted_entry() {
            // TLS already proved possession of this key.
            Some(d) if !d.require_password => Ok(()),
            Some(_) => return deny(&mut tx, &conn, DenyReason::MethodDisabled).await,
            None => {
                s.audit(AuditEvent::Denied, &peer, "untrusted key without code");
                return deny(&mut tx, &conn, DenyReason::BadCredentials).await;
            }
        },
    };
    if let Err(e) = verified {
        let locked_for = s.lockout.lock().unwrap().fail(Instant::now());
        let _ = s.events.send(HostEvent::AuthFailed { addr, locked_for });
        let what = if method == AuthMethod::Password {
            "wrong password"
        } else {
            "wrong code"
        };
        s.audit(AuditEvent::AuthFailed, &peer, what);
        if let Some(d) = locked_for {
            s.audit(
                AuditEvent::Locked,
                &peer,
                &format!("locked for {} s", d.as_secs()),
            );
        }
        tracing::warn!("authentication from {addr} failed: {e:#}");
        return deny(&mut tx, &conn, DenyReason::BadCredentials).await;
    }
    if method != AuthMethod::TrustedKey {
        s.lockout.lock().unwrap().succeed();
    }
    let via = match method {
        AuthMethod::OneTimeCode => {
            // One-time means one time.
            *s.code.lock().unwrap() = nexus_proto::code::generate();
            Via::Code
        }
        AuthMethod::Password => Via::Password,
        AuthMethod::TrustedKey => Via::TrustedKey,
    };

    // ---- decision ----
    if s.busy.swap(true, Ordering::AcqRel) {
        return deny(&mut tx, &conn, DenyReason::Busy).await;
    }
    let _busy = scopeguard(&s.busy);

    let trusted = trusted_entry();
    // (ask?, permissions if not asking)
    let (ask, auto) = match (via, &trusted) {
        (Via::Code, _) => (s.policy.require_consent, s.policy.auto_permissions),
        (_, Some(d)) => (d.ask_consent, d.permissions),
        (Via::Password, None) => (false, s.security.read().unwrap().unattended_permissions),
        (Via::TrustedKey, None) => unreachable!("checked above"),
    };
    let permissions = if ask {
        let (reply, wait) = oneshot::channel();
        let _ = s.events.send(HostEvent::Consent(ConsentRequest {
            peer: peer.clone(),
            via,
            trusted: trusted.is_some(),
            reply,
        }));
        match tokio::time::timeout(CONSENT_TIMEOUT, wait).await {
            Ok(Ok(Some((p, trust)))) => {
                if trust && trusted.is_none() {
                    s.security.write().unwrap().trusted.push(TrustedDevice {
                        fingerprint: fp_hex.clone(),
                        name: peer.name.clone(),
                        added: now_secs(),
                        ask_consent: true,
                        require_password: false,
                        permissions: p,
                    });
                    s.audit(AuditEvent::DeviceTrusted, &peer, "remembered by local user");
                    let _ = s.events.send(HostEvent::TrustedChanged);
                }
                p
            }
            _ => {
                s.audit(AuditEvent::Denied, &peer, "rejected by local user");
                return deny(&mut tx, &conn, DenyReason::RejectedByUser).await;
            }
        }
    } else {
        auto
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
        via,
    });
    let via_s = match via {
        Via::Code => "one-time code",
        Via::Password => "password",
        Via::TrustedKey => "trusted device",
    };
    s.audit(
        AuditEvent::SessionStarted,
        &peer,
        &format!("via {via_s}, control={}", permissions.control),
    );
    tracing::info!(
        "session started with {} ({}) via {via_s}",
        peer.name,
        peer.fingerprint
    );

    let reason = match run_session(&s, &conn, tx, rx, permissions, &peer).await {
        Ok(r) => r,
        Err(e) => format!("{e:#}"),
    };
    conn.close(0u32.into(), b"bye");
    s.audit(AuditEvent::SessionEnded, &peer, &reason);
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

/// Handle a viewer's request to wake a machine on this host's LAN.
/// Needs the `wake` permission, is rate limited, and is audited.
fn wake(
    s: &Shared,
    peer: &PeerSummary,
    permissions: Permissions,
    mac: nexus_proto::wol::MacAddr,
    secure_on: Option<[u8; 6]>,
) -> bool {
    if !permissions.wake {
        s.audit(
            AuditEvent::Denied,
            peer,
            &format!("wake {mac} without permission"),
        );
        return false;
    }
    {
        let now = Instant::now();
        let mut log = s.wake_log.lock().unwrap();
        log.retain(|t| now.duration_since(*t) < WAKE_WINDOW);
        if log.len() >= WAKE_LIMIT {
            s.audit(AuditEvent::Denied, peer, &format!("wake {mac}: rate limit"));
            return false;
        }
        log.push(now);
    }
    let sender = s.wake_sender.lock().unwrap().clone();
    match sender(mac, secure_on) {
        Ok(_) => {
            s.audit(AuditEvent::WakeSent, peer, &mac.to_string());
            true
        }
        Err(e) => {
            tracing::warn!("wake {mac} failed: {e:#}");
            false
        }
    }
}

async fn run_session(
    s: &Arc<Shared>,
    conn: &Connection,
    mut ctl_tx: SendStream,
    mut ctl_rx: RecvStream,
    permissions: Permissions,
    peer: &PeerSummary,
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
    let ctl = Arc::new(VideoControl::new(
        s.media.encoder.fps,
        s.media.encoder.bitrate_kbps,
    ));
    let (fatal_tx, mut fatal_rx) = mpsc::unbounded_channel::<String>();
    let (frames_tx, frames_rx) = mpsc::channel::<TaggedFrame>(1);
    let mut pipeline = permissions.view.then(|| {
        Pipeline::start(
            &s.media,
            monitor,
            ctl.clone(),
            frames_tx.clone(),
            fatal_tx.clone(),
            epoch,
        )
    });
    let video = tokio::spawn(video_sender(conn.clone(), frames_rx, ctl.clone()));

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

    let (clip_tx, mut clip_rx) = mpsc::unbounded_channel::<String>();
    let clipboard = permissions.clipboard.then(|| {
        let tx = clip_tx.clone();
        ClipboardSync::start(s.media.clipboard.clone(), move |t| {
            let _ = tx.send(t);
        })
    });

    // Reading a frame is not cancel-safe, so it gets its own task.
    let (msg_tx, mut msgs) = mpsc::channel(16);
    tasks.push(tokio::spawn(async move {
        loop {
            let m = read_frame::<Control, _>(&mut ctl_rx, MAX_CONTROL).await;
            let last = !matches!(m, Ok(Some(_)));
            if msg_tx.send(m).await.is_err() || last {
                return;
            }
        }
    }));

    let reason = loop {
        tokio::select! {
            _ = s.kick.notified() => {
                let _ = send(&mut ctl_tx, &Control::Disconnect { reason: "host ended the session".into() }).await;
                break "disconnected by host".to_string();
            }
            r = conn.closed() => break format!("connection closed: {r}"),
            Some(e) = fatal_rx.recv() => {
                let _ = send(&mut ctl_tx, &Control::Disconnect { reason: e.clone() }).await;
                let _ = ctl_tx.finish();
                let _ = tokio::time::timeout(Duration::from_millis(500), ctl_tx.stopped()).await;
                break e;
            }
            Some(text) = clip_rx.recv() => {
                if let Err(e) = send(&mut ctl_tx, &Control::Clipboard { text }).await {
                    break format!("control stream error: {e:#}");
                }
            }
            Some(msg) = msgs.recv() => match msg {
                Ok(Some(Control::RequestKeyframe)) => ctl.request_keyframe(),
                Ok(Some(Control::SetQuality { max_fps, max_bitrate_kbps })) => {
                    ctl.set_quality(max_fps, max_bitrate_kbps)
                }
                Ok(Some(Control::Clipboard { text })) => {
                    if let Some(c) = &clipboard {
                        c.set(text);
                    }
                }
                Ok(Some(Control::SelectMonitor { index })) => {
                    if let Some(d) = displays.iter().find(|d| d.index == index) {
                        monitor = index;
                        if let Some(i) = &inject {
                            let _ = i.send(InjectCmd::SetTarget(rect_of(d)));
                        }
                        if permissions.view {
                            drop(pipeline.take()); // stop old thread first
                            pipeline = Some(Pipeline::start(&s.media, monitor, ctl.clone(), frames_tx.clone(), fatal_tx.clone(), epoch));
                        }
                    }
                }
                Ok(Some(Control::WakeRequest { mac, secure_on })) => {
                    let sent = wake(s, peer, permissions, mac, secure_on);
                    if let Err(e) = send(&mut ctl_tx, &Control::WakeResult { mac, sent }).await {
                        break format!("control stream error: {e:#}");
                    }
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

/// One QUIC uni stream per GOP. The viewer drops what is left of an older GOP
/// once a newer one arrives.
async fn video_sender(
    conn: Connection,
    mut rx: mpsc::Receiver<TaggedFrame>,
    ctl: Arc<VideoControl>,
) {
    let mut rate = RateController::new();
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
                let _ = old.finish();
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
                ctl.request_keyframe();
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
        conn.set_send_window(send_window(ctl.kbps.load(Ordering::Relaxed), conn.rtt()));
        let started = Instant::now();
        if write_frame(st, &vf, MAX_VIDEO).await.is_err() {
            cur = None;
            ctl.request_keyframe();
        }
        rate.sent(&ctl, started.elapsed(), Instant::now());
    }
}
