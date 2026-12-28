//! A slow link must cost picture quality, not latency: the host streams
//! incompressible frames through a UDP proxy limited to 2 Mbit/s.

use nexus_capture::{Capturer, Frame, TestPattern};
use nexus_codec::EncoderSettings;
use nexus_core::clipboard::MemoryClipboard;
use nexus_core::host::{HostPolicy, start_host};
use nexus_core::identity::Identity;
use nexus_core::media::MediaFactory;
use nexus_core::node::Node;
use nexus_core::viewer::{ConnectParams, Route, connect};
use nexus_input::{Injector, Rect};
use nexus_proto::p2p::{Input, Permissions};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

const LINK_BYTES_PER_SEC: f64 = 2_000_000.0 / 8.0;
/// Router queue; more than this is dropped.
const QUEUE_BYTES: f64 = 64_000.0;
const TICK_MS: u128 = 40;

struct Null;
impl Injector for Null {
    fn apply(&mut self, _: &Input, _: Rect) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A busy desktop: a seventh of the picture is changing noise (hard to
/// compress), and the time is encoded as the grey level of the rest.
struct Clock {
    epoch: Instant,
    rng: u32,
}
impl Capturer for Clock {
    fn next_frame(&mut self, _: Duration) -> anyhow::Result<Option<Frame>> {
        std::thread::sleep(Duration::from_millis(15));
        let (w, h) = (640u32, 360u32);
        let level = (self.epoch.elapsed().as_millis() / TICK_MS % 200) as u8 + 25;
        let mut rgba = vec![level; (w * h * 4) as usize];
        for b in &mut rgba[(w * 310 * 4) as usize..] {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 17;
            self.rng ^= self.rng << 5;
            *b = self.rng as u8;
        }
        Ok(Some(Frame {
            width: w,
            height: h,
            rgba,
        }))
    }
}

async fn slow_link(host: SocketAddr) -> SocketAddr {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = front.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut a, mut b) = ([0u8; 2048], [0u8; 2048]);
        let mut viewer = None;
        // When the link has finished sending everything queued so far.
        let mut free_at = Instant::now();
        loop {
            tokio::select! {
                Ok((n, from)) = front.recv_from(&mut a) => {
                    viewer = Some(from);
                    let _ = back.send_to(&a[..n], host).await;
                }
                Ok((n, _)) = back.recv_from(&mut b) => {
                    let Some(v) = viewer else { continue };
                    let now = Instant::now();
                    free_at = free_at.max(now);
                    let queued = (free_at - now).as_secs_f64() * LINK_BYTES_PER_SEC;
                    if queued > QUEUE_BYTES {
                        continue; // tail drop
                    }
                    free_at += Duration::from_secs_f64(n as f64 / LINK_BYTES_PER_SEC);
                    let (data, at, front) = (b[..n].to_vec(), free_at, front.clone());
                    tokio::spawn(async move {
                        tokio::time::sleep_until(at.into()).await;
                        let _ = front.send_to(&data, v).await;
                    });
                }
            }
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_link_keeps_latency_low() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("nexus_core=debug")
        .with_test_writer()
        .try_init();
    let node = || Arc::new(Node::bind(Arc::new(Identity::generate().unwrap()), 0).unwrap());
    let epoch = Instant::now();
    let media = MediaFactory {
        displays: Arc::new(|| Ok(vec![TestPattern::display()])),
        capturer: Arc::new(move |_| Ok(Box::new(Clock { epoch, rng: 1 }) as Box<dyn Capturer>)),
        injector: Arc::new(|| Ok(Box::new(Null) as Box<dyn Injector>)),
        clipboard: MemoryClipboard::default().factory(),
        encoder: EncoderSettings::default(), // 6 Mbit/s: three times the link
    };
    let mut policy = HostPolicy::new("slow");
    policy.require_consent = false;
    policy.auto_permissions = Permissions::VIEW_ONLY;
    let hnode = node();
    let (host, _ev) = start_host(hnode.clone(), policy, media, true);
    let port = hnode.local_addr().unwrap().port();
    let proxy = slow_link(([127, 0, 0, 1], port).into()).await;
    let s = connect(
        &node(),
        ConnectParams {
            route: Route::Direct(proxy),
            expected: None,
            code: host.code().to_string(),
            my_name: "v".into(),
        },
        Arc::new(|| {}),
    )
    .await
    .expect("connect");

    // Let it adapt, then sample the age of the picture on screen.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let before = s.frame.lock().unwrap().generation;
    let mut ages = Vec::new();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let shown = {
            let slot = s.frame.lock().unwrap();
            let f = slot.frame.as_ref().expect("a frame");
            f.rgba[((20 * f.width + f.width / 2) * 4) as usize] as i64 - 25
        };
        let now = (epoch.elapsed().as_millis() / TICK_MS % 200) as i64;
        // Codec error may put `shown` slightly ahead of `now`.
        let ticks = (now - shown + 5).rem_euclid(200) - 5;
        ages.push(ticks.max(0) * TICK_MS as i64);
    }
    let frames = s.frame.lock().unwrap().generation - before;
    ages.sort();
    let (median, p90) = (ages[25], ages[45]);
    eprintln!("picture age: median {median} ms, p90 {p90} ms; {frames} frames in 5 s");
    assert!(frames >= 8, "only {frames} frames in 5 s");
    assert!(median < 1500, "median picture age {median} ms");
}
