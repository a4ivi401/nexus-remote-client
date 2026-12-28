//! M3: unattended password (OPAQUE), trusted devices, 2FA, revocation,
//! audit log — end to end over loopback.

use nexus_capture::{Capturer, TestPattern};
use nexus_codec::EncoderSettings;
use nexus_core::audit::{AuditEvent, AuditLog};
use nexus_core::host::{HostEvent, HostHandle, HostPolicy, Via, start_host};
use nexus_core::identity::Identity;
use nexus_core::media::MediaFactory;
use nexus_core::node::Node;
use nexus_core::viewer::{ConnectError, ConnectParams, Route, ViewerSession, connect};
use nexus_input::{Injector, Rect};
use nexus_proto::p2p::{DenyReason, Input, Permissions};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Null;
impl Injector for Null {
    fn apply(&mut self, _: &Input, _: Rect) -> anyhow::Result<()> {
        Ok(())
    }
}

/// What the simulated host user does with consent requests.
#[derive(Clone, Copy, PartialEq)]
enum User {
    Allow,
    AllowAndTrust,
    Reject,
}

struct Host {
    node: Arc<Node>,
    handle: HostHandle,
    audit: Arc<AuditLog>,
    user: Arc<Mutex<User>>,
    asked: Arc<Mutex<Vec<Via>>>,
    started: Arc<Mutex<Vec<(Via, Permissions)>>>,
}

fn host() -> Host {
    let node = Arc::new(Node::bind(Arc::new(Identity::generate().unwrap()), 0).unwrap());
    let audit = Arc::new(AuditLog::open(None));
    let media = MediaFactory {
        displays: Arc::new(|| Ok(vec![TestPattern::display()])),
        capturer: Arc::new(|_| Ok(Box::new(TestPattern::new(320, 240, 15)) as Box<dyn Capturer>)),
        injector: Arc::new(|| Ok(Box::new(Null) as Box<dyn Injector>)),
        clipboard: nexus_core::clipboard::MemoryClipboard::default().factory(),
        encoder: EncoderSettings {
            max_width: 1920,
            max_height: 1200,
            fps: 15,
            bitrate_kbps: 500,
        },
    };
    let mut policy = HostPolicy::new("sec-host");
    policy.audit = Some(audit.clone());
    let (handle, mut ev) = start_host(node.clone(), policy, media, true);
    let user = Arc::new(Mutex::new(User::Allow));
    let asked: Arc<Mutex<Vec<Via>>> = Arc::default();
    let started: Arc<Mutex<Vec<(Via, Permissions)>>> = Arc::default();
    let (u, a, st) = (user.clone(), asked.clone(), started.clone());
    tokio::spawn(async move {
        while let Some(e) = ev.recv().await {
            match e {
                HostEvent::Consent(r) => {
                    a.lock().unwrap().push(r.via);
                    match *u.lock().unwrap() {
                        User::Allow => r.allow(Permissions::FULL),
                        User::AllowAndTrust => r.allow_and_trust(Permissions::FULL),
                        User::Reject => r.deny(),
                    }
                }
                HostEvent::SessionStarted {
                    via, permissions, ..
                } => st.lock().unwrap().push((via, permissions)),
                _ => {}
            }
        }
    });
    Host {
        node,
        handle,
        audit,
        user,
        asked,
        started,
    }
}

fn viewer() -> Arc<Node> {
    Arc::new(Node::bind(Arc::new(Identity::generate().unwrap()), 0).unwrap())
}

async fn dial(v: &Arc<Node>, h: &Host, secret: &str) -> Result<ViewerSession, ConnectError> {
    let addr = SocketAddr::new(
        Ipv4Addr::LOCALHOST.into(),
        h.node.local_addr().unwrap().port(),
    );
    let p = ConnectParams {
        route: Route::Direct(addr),
        expected: None,
        code: secret.into(),
        my_name: "v".into(),
    };
    let s = connect(v, p, Arc::new(|| {})).await;
    // Let the host finish its bookkeeping before the session is torn down.
    tokio::time::sleep(Duration::from_millis(50)).await;
    s
}

async fn end(s: ViewerSession) {
    drop(s);
    tokio::time::sleep(Duration::from_millis(400)).await;
}

const PW: &str = "correct horse battery staple";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unattended_password_login() {
    let h = host();
    let v = viewer();

    // Password logins are refused until enabled.
    let r = dial(&v, &h, PW).await;
    assert!(
        matches!(r, Err(ConnectError::Denied(DenyReason::MethodDisabled))),
        "{:?}",
        r.err()
    );

    let rec = h.handle.set_password(Some(PW)).unwrap().unwrap();
    assert!(
        !rec.windows(PW.len()).any(|w| w == PW.as_bytes()),
        "record must not contain the password"
    );
    let view_only = Permissions::VIEW_ONLY;
    h.handle.set_unattended(true, view_only);

    // Wrong password fails and counts towards lockout.
    let r = dial(&v, &h, "incorrect horse battery").await;
    assert!(matches!(r, Err(ConnectError::AuthFailed)), "{:?}", r.err());

    // Right password: no consent dialog, unattended permissions.
    let s = dial(&v, &h, PW).await.expect("password login");
    assert_eq!(s.permissions, view_only);
    assert!(
        h.asked.lock().unwrap().is_empty(),
        "unattended must not ask"
    );
    assert_eq!(h.started.lock().unwrap().last().unwrap().0, Via::Password);
    end(s).await;

    // A restored record keeps working (simulates restart).
    let h2 = host();
    h2.handle.load_password_record(&rec).unwrap();
    h2.handle.set_unattended(true, view_only);
    dial(&v, &h2, PW).await.expect("restored record");

    // Clearing the password disables the method.
    h.handle.set_password(None).unwrap();
    let r = dial(&v, &h, PW).await;
    assert!(
        matches!(r, Err(ConnectError::Denied(DenyReason::MethodDisabled))),
        "{:?}",
        r.err()
    );

    let events: Vec<_> = h.audit.recent(50).into_iter().map(|e| e.event).collect();
    assert!(events.contains(&AuditEvent::AuthFailed));
    assert!(events.contains(&AuditEvent::SessionStarted));
    assert!(events.contains(&AuditEvent::PasswordChanged));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trusted_device_lifecycle() {
    let h = host();
    let v = viewer();

    // Unknown device without a secret is refused (and not trusted by accident).
    let r = dial(&v, &h, "").await;
    assert!(matches!(r, Err(ConnectError::AuthFailed)), "{:?}", r.err());

    // First session with the code; the host user ticks "remember".
    *h.user.lock().unwrap() = User::AllowAndTrust;
    let s = dial(&v, &h, &h.handle.code()).await.expect("code login");
    end(s).await;
    let trusted = h.handle.trusted();
    assert_eq!(trusted.len(), 1);
    assert_eq!(trusted[0].fingerprint, v.identity.fingerprint().to_hex());
    assert!(trusted[0].ask_consent, "trusting defaults to still asking");

    // Now no code is needed, but the host is still asked.
    *h.user.lock().unwrap() = User::Allow;
    h.asked.lock().unwrap().clear();
    let s = dial(&v, &h, "").await.expect("trusted-key login");
    assert_eq!(*h.asked.lock().unwrap(), vec![Via::TrustedKey]);
    end(s).await;

    // Host user turns off asking for this device: fully unattended.
    let mut d = trusted[0].clone();
    d.ask_consent = false;
    d.permissions = Permissions::VIEW_ONLY;
    h.handle.update_trusted(d.clone());
    h.asked.lock().unwrap().clear();
    let s = dial(&v, &h, "").await.expect("unattended trusted login");
    assert!(h.asked.lock().unwrap().is_empty());
    assert_eq!(s.permissions, Permissions::VIEW_ONLY);
    end(s).await;

    // A *different* device can't use the trust.
    let other = viewer();
    let r = dial(&other, &h, "").await;
    assert!(matches!(r, Err(ConnectError::AuthFailed)), "{:?}", r.err());

    // 2FA: key alone no longer enough; key + password works.
    d.require_password = true;
    h.handle.update_trusted(d);
    h.handle.set_password(Some(PW)).unwrap();
    let r = dial(&v, &h, "").await;
    assert!(
        matches!(r, Err(ConnectError::Denied(DenyReason::MethodDisabled))),
        "{:?}",
        r.err()
    );
    let s = dial(&v, &h, PW).await.expect("key + password");
    end(s).await;
    // ...while the password alone (unattended off) from another device is refused.
    let r = dial(&other, &h, PW).await;
    assert!(
        matches!(r, Err(ConnectError::Denied(DenyReason::MethodDisabled))),
        "{:?}",
        r.err()
    );

    // Revocation.
    h.handle.untrust(&v.identity.fingerprint().to_hex());
    let r = dial(&v, &h, "").await;
    assert!(matches!(r, Err(ConnectError::AuthFailed)), "{:?}", r.err());
    let events: Vec<_> = h.audit.recent(100).into_iter().map(|e| e.event).collect();
    assert!(events.contains(&AuditEvent::DeviceTrusted));
    assert!(events.contains(&AuditEvent::DeviceRemoved));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejection_and_bad_secret() {
    let h = host();
    let v = viewer();
    *h.user.lock().unwrap() = User::Reject;
    let r = dial(&v, &h, &h.handle.code()).await;
    assert!(
        matches!(r, Err(ConnectError::Denied(DenyReason::RejectedByUser))),
        "{:?}",
        r.err()
    );
    assert!(h.handle.trusted().is_empty());
    // Too short to be a password, not a code.
    let r = dial(&v, &h, "abc").await;
    assert!(matches!(r, Err(ConnectError::BadSecret)), "{:?}", r.err());
    // Short passwords are refused at setup.
    assert!(h.handle.set_password(Some("short")).is_err());
}
