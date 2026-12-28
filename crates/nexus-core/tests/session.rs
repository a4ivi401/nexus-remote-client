//! End-to-end: two nodes on loopback, test-pattern capture, recording
//! injector. Covers auth success/failure, lockout, key pinning, video and
//! input delivery.

use nexus_capture::{Capturer, TestPattern};
use nexus_codec::EncoderSettings;
use nexus_core::host::{HostEvent, HostHandle, HostPolicy, start_host};
use nexus_core::identity::Identity;
use nexus_core::media::MediaFactory;
use nexus_core::node::Node;
use nexus_core::viewer::{ConnectError, ConnectParams, Route, ViewerCmd, connect};
use nexus_input::{Injector, Rect};
use nexus_proto::p2p::{DenyReason, Input, Permissions};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Log = Arc<Mutex<Vec<(Input, Rect)>>>;

struct Recorder(Log);
impl Injector for Recorder {
    fn apply(&mut self, ev: &Input, target: Rect) -> anyhow::Result<()> {
        self.0.lock().unwrap().push((ev.clone(), target));
        Ok(())
    }
}

fn media(log: Log) -> MediaFactory {
    MediaFactory {
        displays: Arc::new(|| Ok(vec![TestPattern::display()])),
        capturer: Arc::new(|_| Ok(Box::new(TestPattern::new(320, 240, 30)) as Box<dyn Capturer>)),
        injector: Arc::new(move || Ok(Box::new(Recorder(log.clone())) as Box<dyn Injector>)),
        clipboard: nexus_core::clipboard::MemoryClipboard::default().factory(),
        encoder: EncoderSettings {
            max_width: 1920,
            max_height: 1200,
            fps: 30,
            bitrate_kbps: 1000,
        },
    }
}

fn node() -> Arc<Node> {
    Arc::new(Node::bind(Arc::new(Identity::generate().unwrap()), 0).unwrap())
}

fn addr(n: &Node) -> SocketAddr {
    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), n.local_addr().unwrap().port())
}

struct Setup {
    host_node: Arc<Node>,
    host: HostHandle,
    viewer_node: Arc<Node>,
    log: Log,
}

/// Host whose "user" accepts every consent request with full permissions.
fn setup() -> Setup {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("nexus_core=debug")
        .with_test_writer()
        .try_init();
    let log: Log = Arc::default();
    let host_node = node();
    let policy = HostPolicy {
        name: "test-host".into(),
        require_consent: true,
        auto_permissions: Permissions::default(),
        audit: None,
    };
    let (host, mut events) = start_host(host_node.clone(), policy, media(log.clone()), true);
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            if let HostEvent::Consent(req) = ev {
                req.allow(Permissions::FULL);
            }
        }
    });
    Setup {
        host_node,
        host,
        viewer_node: node(),
        log,
    }
}

fn params(s: &Setup, code: &str) -> ConnectParams {
    ConnectParams {
        route: Route::Direct(addr(&s.host_node)),
        expected: None,
        code: code.into(),
        my_name: "viewer".into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_session() {
    let s = setup();
    let code = s.host.code().to_string();
    let session = connect(&s.viewer_node, params(&s, &code), Arc::new(|| {}))
        .await
        .expect("connect");
    assert_eq!(session.host.name, "test-host");
    assert_eq!(session.host_key, s.host_node.identity.public());
    assert_eq!(session.permissions, Permissions::FULL);
    assert_ne!(s.host.code().as_str(), code, "code must rotate after use");

    // Video arrives and decodes.
    let mut got = 0;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        got = session.frame.lock().unwrap().generation;
        if got >= 5 {
            break;
        }
    }
    assert!(got >= 5, "decoded only {got} frames");
    let (w, h) = {
        let slot = session.frame.lock().unwrap();
        let f = slot.frame.as_ref().unwrap();
        (f.width, f.height)
    };
    assert_eq!((w, h), (320, 240));

    // Input arrives in order with the right target.
    session.send(ViewerCmd::Input(Input::Key {
        usage: 0x04,
        down: true,
    }));
    session.send(ViewerCmd::Input(Input::Key {
        usage: 0x04,
        down: false,
    }));
    session.send(ViewerCmd::MouseMove { x: 65535, y: 0 });
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if s.log.lock().unwrap().len() >= 3 {
            break;
        }
    }
    let log = s.log.lock().unwrap().clone();
    // Keys arrive in order on the reliable stream; motion arrives as a
    // datagram and may overtake them.
    let keys: Vec<_> = log
        .iter()
        .filter(|(e, _)| matches!(e, Input::Key { .. }))
        .map(|(e, _)| e.clone())
        .collect();
    assert_eq!(
        keys,
        vec![
            Input::Key {
                usage: 0x04,
                down: true
            },
            Input::Key {
                usage: 0x04,
                down: false
            }
        ]
    );
    assert!(
        log.iter()
            .any(|(e, _)| *e == Input::MoveAbs { x: 65535, y: 0 })
    );
    assert!(log.iter().all(|(_, r)| *r
        == Rect {
            x: 0,
            y: 0,
            width: 640,
            height: 360
        }));

    // Host-initiated disconnect reaches the viewer.
    s.host.disconnect_active();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if session.is_closed() {
            break;
        }
    }
    assert!(session.is_closed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_code_then_lockout() {
    let s = setup();
    s.host.set_code_for_tests("ABCD1234");
    for i in 0..5 {
        let r = connect(&s.viewer_node, params(&s, "ABCD1235"), Arc::new(|| {})).await;
        assert!(
            matches!(r, Err(ConnectError::AuthFailed)),
            "attempt {i}: {:?}",
            r.err()
        );
    }
    // Locked now — even the right code is refused.
    let r = connect(&s.viewer_node, params(&s, "ABCD1234"), Arc::new(|| {})).await;
    assert!(
        matches!(r, Err(ConnectError::Denied(DenyReason::Locked { .. }))),
        "{:?}",
        r.err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pinned_key_mismatch_is_rejected() {
    let s = setup();
    let code = s.host.code().to_string();
    let mut p = params(&s, &code);
    p.expected = Some(Identity::generate().unwrap().fingerprint()); // someone else's key
    let r = connect(&s.viewer_node, p, Arc::new(|| {})).await;
    assert!(matches!(r, Err(ConnectError::Network(_))), "{:?}", r.err());
    // The correct pin works.
    let mut p = params(&s, &code);
    p.expected = Some(s.host_node.identity.fingerprint());
    connect(&s.viewer_node, p, Arc::new(|| {}))
        .await
        .expect("pinned connect");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejected_by_user() {
    let log: Log = Arc::default();
    let host_node = node();
    let policy = HostPolicy {
        name: "h".into(),
        require_consent: true,
        auto_permissions: Permissions::default(),
        audit: None,
    };
    let (host, mut events) = start_host(host_node.clone(), policy, media(log), true);
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            if let HostEvent::Consent(req) = ev {
                req.deny();
            }
        }
    });
    let p = ConnectParams {
        route: Route::Direct(addr(&host_node)),
        expected: None,
        code: host.code().to_string(),
        my_name: "v".into(),
    };
    let r = connect(&node(), p, Arc::new(|| {})).await;
    assert!(
        matches!(r, Err(ConnectError::Denied(DenyReason::RejectedByUser))),
        "{:?}",
        r.err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clipboard_needs_permission_and_skips_old_content() {
    use nexus_core::clipboard::MemoryClipboard;
    for granted in [true, false] {
        let (hclip, vclip) = (MemoryClipboard::default(), MemoryClipboard::default());
        hclip.copy("copied before the session");
        let host_node = node();
        let mut policy = HostPolicy::new("h");
        policy.require_consent = false;
        policy.auto_permissions = Permissions {
            clipboard: granted,
            ..Permissions::FULL
        };
        let mut m = media(Arc::default());
        m.clipboard = hclip.factory();
        let (host, _ev) = start_host(host_node.clone(), policy, m, true);
        let p = ConnectParams {
            route: Route::Direct(addr(&host_node)),
            expected: None,
            code: host.code().to_string(),
            my_name: "v".into(),
        };
        let s = connect(&node(), p, Arc::new(|| {})).await.expect("connect");
        s.share_clipboard(Some(vclip.factory()));
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(vclip.text(), "", "old content must stay private");

        vclip.copy("from viewer");
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let want = if granted {
            "from viewer"
        } else {
            "copied before the session"
        };
        assert_eq!(hclip.text(), want);

        hclip.copy("from host");
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let want = if granted { "from host" } else { "from viewer" };
        assert_eq!(vclip.text(), want);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capture_recovers_after_an_error() {
    use std::sync::atomic::{AtomicU32, Ordering};
    /// Works for a few frames, then fails like a display going away.
    struct Flaky(TestPattern, u32);
    impl Capturer for Flaky {
        fn next_frame(&mut self, t: Duration) -> anyhow::Result<Option<nexus_capture::Frame>> {
            self.1 += 1;
            anyhow::ensure!(self.1 < 5, "display lost");
            self.0.next_frame(t)
        }
    }
    let opened = Arc::new(AtomicU32::new(0));
    let o = opened.clone();
    let host_node = node();
    let mut policy = HostPolicy::new("h");
    policy.require_consent = false;
    policy.auto_permissions = Permissions::VIEW_ONLY;
    let mut m = media(Arc::default());
    m.capturer = Arc::new(move |_| {
        o.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(Flaky(TestPattern::new(320, 240, 30), 0)) as Box<dyn Capturer>)
    });
    let (host, _ev) = start_host(host_node.clone(), policy, m, true);
    let p = ConnectParams {
        route: Route::Direct(addr(&host_node)),
        expected: None,
        code: host.code().to_string(),
        my_name: "v".into(),
    };
    let s = connect(&node(), p, Arc::new(|| {})).await.expect("connect");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(opened.load(Ordering::Relaxed) >= 3, "capture is reopened");
    assert!(s.frame.lock().unwrap().generation >= 8, "video continues");
    assert!(!s.is_closed());
}
