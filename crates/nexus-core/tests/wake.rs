//! Wake-on-LAN through another host in the target's network.

use nexus_capture::{Capturer, TestPattern};
use nexus_codec::EncoderSettings;
use nexus_core::audit::{AuditEvent, AuditLog};
use nexus_core::config::BookEntry;
use nexus_core::host::{HostHandle, HostPolicy, TrustedDevice, start_host};
use nexus_core::identity::Identity;
use nexus_core::media::MediaFactory;
use nexus_core::node::Node;
use nexus_core::viewer::{ConnectParams, Route, WakeError, wake_via};
use nexus_input::{Injector, Rect};
use nexus_proto::p2p::{Input, Permissions};
use nexus_proto::wol::MacAddr;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

struct Null;
impl Injector for Null {
    fn apply(&mut self, _: &Input, _: Rect) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Relay {
    node: Arc<Node>,
    handle: HostHandle,
    sent: Arc<Mutex<Vec<MacAddr>>>,
    audit: Arc<AuditLog>,
}

fn relay_host() -> Relay {
    let node = Arc::new(Node::bind(Arc::new(Identity::generate().unwrap()), 0).unwrap());
    let audit = Arc::new(AuditLog::open(None));
    let media = MediaFactory {
        displays: Arc::new(|| Ok(vec![TestPattern::display()])),
        capturer: Arc::new(|_| Ok(Box::new(TestPattern::new(320, 240, 15)) as Box<dyn Capturer>)),
        injector: Arc::new(|| Ok(Box::new(Null) as Box<dyn Injector>)),
        clipboard: nexus_core::clipboard::MemoryClipboard::default().factory(),
        encoder: EncoderSettings::default(),
    };
    let mut policy = HostPolicy::new("lan-relay");
    policy.audit = Some(audit.clone());
    let (handle, mut ev) = start_host(node.clone(), policy, media, true);
    tokio::spawn(async move { while ev.recv().await.is_some() {} });
    let sent: Arc<Mutex<Vec<MacAddr>>> = Arc::default();
    let s = sent.clone();
    handle.set_wake_sender(Arc::new(move |mac, _| {
        s.lock().unwrap().push(mac);
        Ok(1)
    }));
    Relay {
        node,
        handle,
        sent,
        audit,
    }
}

/// Trust `viewer` on the relay host with the given permissions, no prompts.
fn trust(r: &Relay, viewer: &Node, permissions: Permissions) {
    r.handle.set_trusted(vec![TrustedDevice {
        fingerprint: viewer.identity.fingerprint().to_hex(),
        name: "me".into(),
        added: 0,
        ask_consent: false,
        require_password: false,
        permissions,
    }]);
}

const WAKE_ONLY: Permissions = Permissions {
    view: false,
    control: false,
    clipboard: false,
    files: false,
    wake: true,
};

fn params(r: &Relay) -> ConnectParams {
    let addr = SocketAddr::new(
        Ipv4Addr::LOCALHOST.into(),
        r.node.local_addr().unwrap().port(),
    );
    ConnectParams {
        route: Route::Direct(addr),
        expected: Some(r.node.identity.fingerprint()),
        code: String::new(),
        my_name: "me".into(),
    }
}

fn viewer() -> Arc<Node> {
    Arc::new(Node::bind(Arc::new(Identity::generate().unwrap()), 0).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wake_through_trusted_lan_host() {
    let r = relay_host();
    let v = viewer();
    trust(&r, &v, WAKE_ONLY);
    let macs = [
        MacAddr([0x02, 1, 2, 3, 4, 5]),
        MacAddr([0x02, 9, 9, 9, 9, 9]),
    ];
    wake_via(&v, params(&r), &macs, None).await.expect("wake");
    assert_eq!(*r.sent.lock().unwrap(), macs.to_vec());
    let events: Vec<_> = r.audit.recent(20).into_iter().map(|e| e.event).collect();
    assert!(events.contains(&AuditEvent::WakeSent));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wake_needs_the_permission() {
    let r = relay_host();
    let v = viewer();
    // Trusted, can view, but may not wake others.
    trust(&r, &v, Permissions::VIEW_ONLY);
    let res = wake_via(&v, params(&r), &[MacAddr([0x02, 1, 2, 3, 4, 5])], None).await;
    assert!(matches!(res, Err(WakeError::NotAllowed)), "{res:?}");
    assert!(r.sent.lock().unwrap().is_empty(), "no packet may be sent");
    // An untrusted device can't even start.
    let stranger = viewer();
    let res = wake_via(
        &stranger,
        params(&r),
        &[MacAddr([0x02, 1, 2, 3, 4, 5])],
        None,
    )
    .await;
    assert!(matches!(res, Err(WakeError::Connect(_))), "{res:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wake_is_rate_limited() {
    let r = relay_host();
    let v = viewer();
    trust(&r, &v, WAKE_ONLY);
    let mac = MacAddr([0x02, 7, 7, 7, 7, 7]);
    let mut ok = 0;
    for _ in 0..12 {
        match wake_via(&v, params(&r), &[mac], None).await {
            Ok(()) => ok += 1,
            Err(WakeError::NotAllowed) => break,
            Err(e) => {
                // The previous session may still be closing on the host.
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let _ = e;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    assert_eq!(ok, 10, "exactly the limit is allowed");
    assert_eq!(r.sent.lock().unwrap().len(), 10);
    let _ = &r.handle;
}

#[test]
fn relay_candidates_share_a_subnet() {
    fn e(name: &str, fp: &str, addr: Option<&str>) -> BookEntry {
        BookEntry {
            name: name.into(),
            addr: addr.map(|a| a.parse().unwrap()),
            fingerprint: fp.into(),
            device_id: None,
            macs: vec![],
            wake_via: None,
        }
    }
    let target = e("nas", "a", Some("192.168.1.50:7710"));
    let book = [
        target.clone(),
        e("laptop", "b", Some("192.168.1.20:7710")),
        e("office", "c", Some("10.0.0.5:7710")),
        e("public", "d", Some("203.0.113.9:7710")),
        e("unknown", "f", None),
    ];
    let names: Vec<_> = target
        .relay_candidates(&book)
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, ["laptop"]);
}
