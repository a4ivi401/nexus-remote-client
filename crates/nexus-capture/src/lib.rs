//! Screen capture abstraction.
//!
//! Platform backends come from `xcap`'s video recorders (ScreenCaptureKit on
//! macOS, DXGI Desktop Duplication on Windows). Frames are RGBA8, tightly
//! packed. [`TestPattern`] is a deterministic source for tests and headless
//! runs.
#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub index: u8,
    pub name: String,
    /// Position/size in the OS's input coordinate space (points on macOS,
    /// pixels on Windows) — what input injection must target.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// RGBA8, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

/// Not `Send`: platform capturers are thread-affine, so create them on the
/// thread that pulls frames.
pub trait Capturer {
    /// Wait up to `timeout` for the next *changed* frame. `Ok(None)` means
    /// the screen did not change.
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>>;
}

/// Enumerate displays; index 0 is the primary display.
pub fn displays() -> Result<Vec<DisplayInfo>> {
    let mut mons = xcap::Monitor::all().context("enumerating monitors")?;
    mons.sort_by_key(|m| !m.is_primary().unwrap_or(false));
    mons.iter()
        .enumerate()
        .map(|(i, m)| {
            Ok(DisplayInfo {
                index: i as u8,
                name: m
                    .friendly_name()
                    .or_else(|_| m.name())
                    .unwrap_or_else(|_| format!("Display {}", i + 1)),
                x: m.x()?,
                y: m.y()?,
                width: m.width()?,
                height: m.height()?,
                primary: m.is_primary().unwrap_or(i == 0),
            })
        })
        .collect()
}

/// Open the platform capturer for display `index` (same order as
/// [`displays`]). Must be called on the thread that will pull frames.
pub fn open(index: u8) -> Result<Box<dyn Capturer>> {
    let mut mons = xcap::Monitor::all()?;
    mons.sort_by_key(|m| !m.is_primary().unwrap_or(false));
    let Some(mon) = mons.into_iter().nth(index as usize) else {
        bail!("display {index} not found");
    };
    match mon.video_recorder() {
        Ok((rec, rx)) => {
            rec.start()
                .context("starting screen recorder (screen recording permission?)")?;
            Ok(Box::new(RecorderCapturer { _rec: rec, rx }))
        }
        Err(e) => {
            tracing::warn!("video recorder unavailable ({e}); falling back to polling screenshots");
            Ok(Box::new(PollingCapturer { mon, last: None }))
        }
    }
}

struct RecorderCapturer {
    _rec: xcap::VideoRecorder,
    rx: Receiver<xcap::Frame>,
}

impl Capturer for RecorderCapturer {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>> {
        let mut f = match self.rx.recv_timeout(timeout) {
            Ok(f) => f,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("screen recorder stopped"),
        };
        // Drain backlog: only the newest frame matters.
        while let Ok(newer) = self.rx.try_recv() {
            f = newer;
        }
        Ok(Some(Frame {
            width: f.width,
            height: f.height,
            rgba: f.raw,
        }))
    }
}

struct PollingCapturer {
    mon: xcap::Monitor,
    last: Option<Instant>,
}

impl Capturer for PollingCapturer {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>> {
        let period = Duration::from_millis(50);
        if let Some(t) = self.last {
            let wait = period.saturating_sub(t.elapsed()).min(timeout);
            std::thread::sleep(wait);
        }
        self.last = Some(Instant::now());
        let img = self.mon.capture_image()?;
        Ok(Some(Frame {
            width: img.width(),
            height: img.height(),
            rgba: img.into_raw(),
        }))
    }
}

/// Moving-gradient test source at a fixed frame rate.
pub struct TestPattern {
    pub width: u32,
    pub height: u32,
    fps: u32,
    n: u32,
    next: Instant,
}

impl TestPattern {
    pub fn new(width: u32, height: u32, fps: u32) -> Self {
        Self {
            width,
            height,
            fps,
            n: 0,
            next: Instant::now(),
        }
    }

    pub fn display() -> DisplayInfo {
        DisplayInfo {
            index: 0,
            name: "Test pattern".into(),
            x: 0,
            y: 0,
            width: 640,
            height: 360,
            primary: true,
        }
    }
}

impl Capturer for TestPattern {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>> {
        let now = Instant::now();
        if self.next > now {
            let wait = self.next - now;
            if wait > timeout {
                std::thread::sleep(timeout);
                return Ok(None);
            }
            std::thread::sleep(wait);
        }
        self.next += Duration::from_secs(1) / self.fps;
        self.n = self.n.wrapping_add(1);
        let (w, h) = (self.width, self.height);
        let mut rgba = vec![255u8; (w * h * 4) as usize];
        let shift = self.n * 4;
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                rgba[i] = ((x + shift) % 256) as u8;
                rgba[i + 1] = (y % 256) as u8;
                rgba[i + 2] = ((x + y) / 4 % 256) as u8;
            }
        }
        Ok(Some(Frame {
            width: w,
            height: h,
            rgba,
        }))
    }
}
