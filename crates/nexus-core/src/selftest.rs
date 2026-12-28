//! End-to-end check of a rendezvous/relay server from one computer: two
//! throw-away clients (synthetic screen, no input injection, private
//! clipboards) talk to each other through it.

use crate::clipboard::MemoryClipboard;
use crate::host::{HostEvent, HostPolicy, start_host};
use crate::media::MediaFactory;
use crate::node::Node;
use crate::rendezvous::{RdvClient, RdvConfig, RdvStatus};
use crate::tls::Identity;
use crate::viewer::{
    ConnectError, ConnectParams, PathKind, Route, ViewerCmd, ViewerSession, connect,
};
use anyhow::{Result, anyhow, ensure};
use nexus_capture::{Capturer, TestPattern};
use nexus_codec::EncoderSettings;
use nexus_input::{Injector, Rect};
use nexus_proto::identity::DeviceId;
use nexus_proto::p2p::{Input, Permissions};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

type InputLog = Arc<Mutex<Vec<Input>>>;

struct Recorder(InputLog);
impl Injector for Recorder {
    fn apply(&mut self, ev: &Input, _: Rect) -> Result<()> {
        self.0.lock().unwrap().push(ev.clone());
        Ok(())
    }
}

pub struct Check {
    pub name: &'static str,
    pub result: Result<String>,
}

/// Poll `f` until it returns true, up to `secs`.
async fn until(secs: u64, f: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f()
}

/// Wait for the first registration attempt to succeed or fail (a normal
/// client keeps retrying, which would hide the reason).
async fn registered(c: &RdvClient) -> Result<DeviceId> {
    let mut w = c.watch();
    let done = w.wait_for(|s| matches!(s, RdvStatus::Online { .. } | RdvStatus::Error(_)));
    match &*tokio::time::timeout(Duration::from_secs(15), done)
        .await
        .map_err(|_| anyhow!("timed out"))??
    {
        RdvStatus::Online { device_id, .. } => Ok(*device_id),
        RdvStatus::Error(e) => Err(anyhow!("{e}")),
        _ => unreachable!(),
    }
}

/// Run all checks; `report` is called after each one. Returns whether all
/// passed. Device keys are kept in `keys`, so repeated runs reuse the same
/// two IDs instead of filling up the server's registry.
pub async fn run(server: RdvConfig, keys: Option<&Path>, mut report: impl FnMut(&Check)) -> bool {
    let mut ok = true;
    let mut step = |name, result: Result<String>| {
        let pass = result.is_ok();
        ok &= pass;
        report(&Check { name, result });
        pass
    };

    let setup = async {
        let ident = |n: &str| -> Result<Arc<Identity>> {
            Ok(Arc::new(match keys {
                Some(d) => {
                    std::fs::create_dir_all(d)?;
                    Identity::load_or_create(&d.join(n))?.0
                }
                None => Identity::generate()?,
            }))
        };
        let h = Arc::new(Node::bind(ident("selftest-host.key")?, 0)?);
        let v = Arc::new(Node::bind(ident("selftest-viewer.key")?, 0)?);
        let hr = RdvClient::start(h.clone(), server.clone());
        let vr = RdvClient::start(v.clone(), server);
        let id = registered(&hr).await?;
        registered(&vr).await?;
        anyhow::Ok((h, v, hr, vr, id))
    }
    .await;
    let (hnode, vnode, hrdv, vrdv, id) = match setup {
        Ok(x) => x,
        Err(e) => {
            step("register with the server", Err(e));
            return false;
        }
    };
    let key = match hrdv.status() {
        RdvStatus::Online { server_fp, .. } => server_fp.to_hex(),
        _ => String::new(),
    };
    step(
        "register with the server",
        Ok(format!("ID {id}, server key {key}")),
    );

    let inputs: InputLog = Arc::default();
    let (hclip, vclip) = (MemoryClipboard::default(), MemoryClipboard::default());
    let log = inputs.clone();
    let media = MediaFactory {
        displays: Arc::new(|| Ok(vec![TestPattern::display()])),
        capturer: Arc::new(|_| Ok(Box::new(TestPattern::new(640, 360, 30)) as Box<dyn Capturer>)),
        injector: Arc::new(move || Ok(Box::new(Recorder(log.clone())) as Box<dyn Injector>)),
        clipboard: hclip.factory(),
        encoder: EncoderSettings::default(),
    };
    let (host, mut events) =
        start_host(hnode.clone(), HostPolicy::new("selftest-host"), media, true);
    let ended = Arc::new(Notify::new());
    let e2 = ended.clone();
    let consent = tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            match ev {
                HostEvent::Consent(r) => r.allow(Permissions::FULL),
                HostEvent::SessionEnded { .. } => e2.notify_one(),
                _ => {}
            }
        }
    });

    let dial = async |code: String, force_relay: bool| -> Result<ViewerSession, ConnectError> {
        let p = ConnectParams {
            route: Route::Server {
                rdv: vrdv.clone(),
                target: id,
                force_relay,
            },
            expected: Some(hnode.identity.fingerprint()),
            code,
            my_name: "selftest-viewer".into(),
        };
        connect(&vnode, p, Arc::new(|| {})).await
    };

    let wrong = nexus_proto::code::generate().to_string();
    step(
        "wrong code is rejected",
        match dial(wrong, true).await {
            Err(ConnectError::AuthFailed) => Ok(String::new()),
            Err(e) => Err(e.into()),
            Ok(_) => Err(anyhow!("a wrong code was accepted")),
        },
    );

    let r = dial(host.code().to_string(), false).await;
    let connected = r.is_ok();
    step(
        "connect by ID",
        r.map_err(Into::into).map(|s| {
            format!(
                "{}, {} ms",
                match s.path {
                    PathKind::Direct => "direct path",
                    PathKind::Relay => "no direct path, used the relay",
                },
                s.rtt().as_millis()
            )
        }),
    );
    if connected {
        let _ = tokio::time::timeout(Duration::from_secs(5), ended.notified()).await;
    }

    match dial(host.code().to_string(), true).await {
        Err(e) => {
            step("connect through the relay", Err(e.into()));
        }
        Ok(s) => {
            step(
                "connect through the relay",
                Ok(format!("{}, {} ms", s.remote_addr, s.rtt().as_millis())),
            );

            let count = || s.frame.lock().unwrap().generation;
            until(10, || count() > 0).await;
            let (n0, t0) = (count(), Instant::now());
            tokio::time::sleep(Duration::from_secs(3)).await;
            let fps = (count() - n0) as f64 / t0.elapsed().as_secs_f64();
            step(
                "video over the relay",
                if fps >= 15.0 {
                    Ok(format!("{fps:.0} fps"))
                } else if fps >= 3.0 {
                    Ok(format!("{fps:.0} fps — slow network or computer"))
                } else {
                    Err(anyhow!("only {fps:.1} fps"))
                },
            );

            let key = Input::Key {
                usage: 0x04,
                down: true,
            };
            s.send(ViewerCmd::Input(key.clone()));
            let got = until(5, || inputs.lock().unwrap().contains(&key)).await;
            step(
                "input over the relay",
                got.then(String::new)
                    .ok_or_else(|| anyhow!("key press did not arrive")),
            );

            s.share_clipboard(Some(vclip.factory()));
            let clip = async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                vclip.copy("viewer → host");
                ensure!(
                    until(5, || hclip.text() == "viewer → host").await,
                    "viewer → host text did not arrive"
                );
                hclip.copy("host → viewer");
                ensure!(
                    until(5, || vclip.text() == "host → viewer").await,
                    "host → viewer text did not arrive"
                );
                Ok("both directions".to_string())
            }
            .await;
            step("clipboard over the relay", clip);
        }
    }
    consent.abort();
    hrdv.shutdown();
    vrdv.shutdown();
    ok
}
