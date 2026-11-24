//! Smoke test with the real screen: host (OS capture, no input injection)
//! and viewer in one process over loopback. Prints decoded frame stats.
//!
//!     cargo run --release -p nexus-core --example loopback

use nexus_core::host::{HostPolicy, start_host};
use nexus_core::identity::Identity;
use nexus_core::media::MediaFactory;
use nexus_core::node::Node;
use nexus_core::viewer::{ConnectParams, Route, connect};
use nexus_input::{Injector, Rect};
use nexus_proto::p2p::{Input, Permissions};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Null;
impl Injector for Null {
    fn apply(&mut self, _: &Input, _: Rect) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter("info").init();
    println!("displays: {:#?}", nexus_capture::displays()?);
    let host_node = Arc::new(Node::bind(Arc::new(Identity::generate()?), 0)?);
    let mut media = MediaFactory::os();
    media.injector = Arc::new(|| Ok(Box::new(Null) as Box<dyn Injector>));
    let policy = HostPolicy {
        name: "loopback".into(),
        require_consent: false,
        auto_permissions: Permissions::VIEW_ONLY,
        audit: None,
    };
    let (host, _ev) = start_host(host_node.clone(), policy, media, true);

    let viewer = Arc::new(Node::bind(Arc::new(Identity::generate()?), 0)?);
    let addr = ([127, 0, 0, 1], host_node.local_addr()?.port()).into();
    let s = connect(
        &viewer,
        ConnectParams {
            route: Route::Direct(addr),
            expected: None,
            code: host.code().to_string(),
            my_name: "v".into(),
        },
        Arc::new(|| {}),
    )
    .await?;
    println!("connected; monitors: {:?}", s.monitors);
    let t0 = Instant::now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let slot = s.frame.lock().unwrap();
    let n = slot.generation;
    match &slot.frame {
        Some(f) => {
            let lit = f
                .rgba
                .chunks(4)
                .filter(|p| p[0] as u32 + p[1] as u32 + p[2] as u32 > 30)
                .count();
            println!(
                "decoded {n} frames in {:?}; last {}x{}, {:.1}% non-black pixels",
                t0.elapsed(),
                f.width,
                f.height,
                100.0 * lit as f64 / (f.width * f.height) as f64
            );
        }
        None => println!("no frames decoded (screen recording permission?)"),
    }
    Ok(())
}
