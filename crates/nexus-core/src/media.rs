//! Host-side media: capture → encode thread, and the input injection thread.

use crate::clipboard::{self, ClipboardFn};
use crate::rate::VideoControl;
use anyhow::{Result, bail};
use nexus_capture::{Capturer, DisplayInfo};
use nexus_codec::{EncodedFrame, EncoderSettings, VideoEncoder};
use nexus_input::{Injector, Rect};
use nexus_proto::p2p::Input;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub type DisplaysFn = dyn Fn() -> Result<Vec<DisplayInfo>> + Send + Sync;
pub type CapturerFn = dyn Fn(u8) -> Result<Box<dyn Capturer>> + Send + Sync;
pub type InjectorFn = dyn Fn() -> Result<Box<dyn Injector>> + Send + Sync;

/// Pluggable host media backends (real OS backends or test doubles).
#[derive(Clone)]
pub struct MediaFactory {
    pub displays: Arc<DisplaysFn>,
    pub capturer: Arc<CapturerFn>,
    pub injector: Arc<InjectorFn>,
    pub clipboard: Arc<ClipboardFn>,
    pub encoder: EncoderSettings,
}

impl MediaFactory {
    pub fn os() -> Self {
        Self {
            displays: Arc::new(nexus_capture::displays),
            capturer: Arc::new(nexus_capture::open),
            injector: Arc::new(|| {
                Ok(Box::new(nexus_input::OsInjector::new()?) as Box<dyn Injector>)
            }),
            clipboard: clipboard::os(),
            encoder: EncoderSettings::default(),
        }
    }
}

pub struct TaggedFrame {
    pub monitor: u8,
    pub frame: EncodedFrame,
    pub pts_us: u64,
}

/// Give up when no picture could be captured for this long.
const CAPTURE_GIVE_UP: Duration = Duration::from_secs(30);

/// A running capture+encode thread. Stops when dropped.
pub struct Pipeline {
    stop: Arc<AtomicBool>,
}

impl Pipeline {
    pub fn start(
        factory: &MediaFactory,
        monitor: u8,
        ctl: Arc<VideoControl>,
        tx: mpsc::Sender<TaggedFrame>,
        fatal: mpsc::UnboundedSender<String>,
        epoch: Instant,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (s, f) = (stop.clone(), factory.clone());
        std::thread::Builder::new()
            .name(format!("capture-{monitor}"))
            .spawn(move || {
                // Capture breaks for a while when the display changes, sleeps
                // or shows a secure desktop: reopen it instead of freezing.
                let mut last_ok = Instant::now();
                while let Err(e) = run(&f, monitor, &s, &ctl, &tx, epoch, &mut last_ok) {
                    if s.load(Ordering::Relaxed) {
                        break;
                    }
                    if last_ok.elapsed() > CAPTURE_GIVE_UP {
                        tracing::error!("screen capture stopped: {e:#}");
                        let _ = fatal.send(format!("screen capture failed: {e:#}"));
                        break;
                    }
                    tracing::warn!("screen capture interrupted, retrying: {e:#}");
                    std::thread::sleep(Duration::from_millis(500));
                }
            })
            .expect("spawning capture thread");
        Self { stop }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(
    f: &MediaFactory,
    monitor: u8,
    stop: &AtomicBool,
    ctl: &VideoControl,
    tx: &mpsc::Sender<TaggedFrame>,
    epoch: Instant,
    last_ok: &mut Instant,
) -> Result<()> {
    let mut cap = (f.capturer)(monitor)?;
    let mut enc = VideoEncoder::new(f.encoder);
    let mut last = None;
    let mut force = true;
    let opened = Instant::now();
    let mut next_at = Instant::now();

    // The newest picture has not been sent yet.
    let mut pending = false;

    while !stop.load(Ordering::Relaxed) {
        let wait = Duration::from_millis(if pending { 5 } else { 100 });
        if let Some(fr) = cap.next_frame(wait)? {
            last = Some(fr);
            pending = true;
        }
        if last.is_some() {
            *last_ok = Instant::now();
        } else if opened.elapsed() > Duration::from_secs(10) {
            bail!("no picture from the screen (is the screen recording permission granted?)");
        }
        if ctl.keyframe.swap(false, Ordering::Relaxed) {
            force = true;
        }
        if !pending && !force {
            continue;
        }
        let Some(fr) = &last else { continue };
        // Encode only what can be sent. While the network is busy, newer
        // captures replace older ones; no encoded frame is ever thrown away,
        // so the stream never has to restart with a (large) keyframe.
        let slot = match tx.try_reserve() {
            Ok(s) => s,
            Err(mpsc::error::TrySendError::Full(())) => {
                pending = true;
                continue;
            }
            Err(mpsc::error::TrySendError::Closed(())) => break,
        };

        // Pace to the target frame rate; newer captures replace older ones.
        let now = Instant::now();
        if now < next_at {
            std::thread::sleep(next_at - now);
        }
        let fps = ctl.fps.load(Ordering::Relaxed).max(1);
        next_at = Instant::now() + Duration::from_secs(1) / fps;
        enc.set_fps(fps);
        enc.set_bitrate_kbps(ctl.kbps.load(Ordering::Relaxed));

        let pts_us = epoch.elapsed().as_micros() as u64;
        if let Some(frame) = enc.encode(&fr.rgba, fr.width, fr.height, force)? {
            force = false;
            pending = false;
            slot.send(TaggedFrame {
                monitor,
                frame,
                pts_us,
            });
        } else {
            // Skipped by the encoder's rate control: try again, or the last
            // change would stay invisible on a now static screen.
            pending = true;
        }
    }
    Ok(())
}

pub enum InjectCmd {
    Event(Input),
    SetTarget(Rect),
}

/// Spawn the injector thread. If injection is unavailable (e.g. missing
/// Accessibility permission) the error is logged and events are discarded.
pub fn spawn_injector(factory: &MediaFactory, target: Rect) -> std::sync::mpsc::Sender<InjectCmd> {
    let (tx, rx) = std::sync::mpsc::channel::<InjectCmd>();
    let f = factory.injector.clone();
    std::thread::Builder::new()
        .name("injector".into())
        .spawn(move || {
            let mut inj = match f() {
                Ok(i) => i,
                Err(e) => {
                    tracing::error!("input injection unavailable: {e:#}");
                    return;
                }
            };
            let mut target = target;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    InjectCmd::SetTarget(r) => target = r,
                    InjectCmd::Event(ev) => {
                        if let Err(e) = inj.apply(&ev, target) {
                            // Never log the event: it may be part of a password.
                            tracing::warn!("input injection failed: {e:#}");
                        }
                    }
                }
            }
            let _ = inj.apply(&Input::ReleaseAll, target);
        })
        .expect("spawning injector thread");
    tx
}

pub fn rect_of(d: &DisplayInfo) -> Rect {
    Rect {
        x: d.x,
        y: d.y,
        width: d.width,
        height: d.height,
    }
}
