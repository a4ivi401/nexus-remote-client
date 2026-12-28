//! Video rate control: what the viewer asked for, and what the network can
//! currently carry.
//!
//! The QUIC send window is kept small ([`send_window`]), so writing a frame
//! blocks as soon as the network falls behind. The time a write takes is
//! therefore a direct congestion signal, and little stale video is queued.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

pub const MIN_KBPS: u32 = 300;
pub const MAX_KBPS: u32 = 20_000;
pub const MAX_FPS: u32 = 60;

/// A write slower than this means the network can't keep up.
const SLOW: Duration = Duration::from_millis(120);
const BACKOFF_EVERY: Duration = Duration::from_millis(500);
const GROW_AFTER: Duration = Duration::from_secs(3);

/// How much sent-but-unacknowledged data to allow: what the target bitrate
/// needs for one round trip, plus about 150 ms of queue.
pub fn send_window(kbps: u32, rtt: Duration) -> u64 {
    let bytes_per_sec = kbps as f64 * 1000.0 / 8.0;
    let secs = rtt.as_secs_f64() + 0.15;
    ((bytes_per_sec * secs) as u64).clamp(48 * 1024, 2 * 1024 * 1024)
}

/// Settings shared between the session, the encoder thread and the sender.
pub struct VideoControl {
    pub keyframe: AtomicBool,
    pub fps: AtomicU32,
    /// Upper limit (viewer preference).
    pub max_kbps: AtomicU32,
    /// Current encoder target.
    pub kbps: AtomicU32,
}

impl VideoControl {
    pub fn new(fps: u32, kbps: u32) -> Self {
        Self {
            keyframe: AtomicBool::new(true),
            fps: AtomicU32::new(fps.clamp(1, MAX_FPS)),
            max_kbps: AtomicU32::new(kbps),
            kbps: AtomicU32::new(kbps),
        }
    }

    pub fn request_keyframe(&self) {
        self.keyframe.store(true, Relaxed);
    }

    pub fn set_quality(&self, max_fps: u8, max_kbps: u32) {
        let k = max_kbps.clamp(MIN_KBPS, MAX_KBPS);
        self.fps.store((max_fps as u32).clamp(1, MAX_FPS), Relaxed);
        // Start at the new limit; congestion brings it down if needed.
        self.max_kbps.store(k, Relaxed);
        self.kbps.store(k, Relaxed);
    }
}

/// Multiplicative decrease on congestion, gentle growth while it is quiet.
pub struct RateController {
    last_change: Option<Instant>,
}

impl RateController {
    pub fn new() -> Self {
        Self { last_change: None }
    }

    /// Record that sending one frame took `took`.
    pub fn sent(&mut self, ctl: &VideoControl, took: Duration, now: Instant) {
        let cur = ctl.kbps.load(Relaxed);
        let max = ctl.max_kbps.load(Relaxed);
        let since = self.last_change.map(|t| now.duration_since(t));
        let next = if took > SLOW {
            if since.is_some_and(|d| d < BACKOFF_EVERY) {
                return;
            }
            (cur * 7 / 10).max(MIN_KBPS.min(max))
        } else {
            if since.is_none() {
                self.last_change = Some(now);
                return;
            }
            if cur >= max || since.is_some_and(|d| d < GROW_AFTER) {
                return;
            }
            (cur + cur / 8 + 1).min(max)
        };
        self.last_change = Some(now);
        if next != cur {
            tracing::debug!("video bitrate {cur} -> {next} kbit/s");
            // Lose the race against a concurrent `set_quality`, if any.
            let _ = ctl.kbps.compare_exchange(cur, next, Relaxed, Relaxed);
        }
    }
}

impl Default for RateController {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_off_and_recovers() {
        let ctl = VideoControl::new(30, 6000);
        let mut rc = RateController::new();
        let mut t = Instant::now();
        let slow = Duration::from_millis(400);
        for _ in 0..40 {
            t += Duration::from_millis(600);
            rc.sent(&ctl, slow, t);
        }
        assert_eq!(ctl.kbps.load(Relaxed), MIN_KBPS, "falls to the floor");
        for _ in 0..60 {
            t += Duration::from_millis(3100);
            rc.sent(&ctl, Duration::from_millis(1), t);
        }
        assert_eq!(ctl.kbps.load(Relaxed), 6000, "recovers, never above max");
    }

    #[test]
    fn one_step_per_congestion_event() {
        let ctl = VideoControl::new(30, 6000);
        let mut rc = RateController::new();
        let t = Instant::now();
        for i in 0..10 {
            rc.sent(
                &ctl,
                Duration::from_millis(200),
                t + Duration::from_millis(i * 10),
            );
        }
        assert_eq!(ctl.kbps.load(Relaxed), 4200);
    }

    #[test]
    fn quality_is_clamped() {
        let ctl = VideoControl::new(30, 6000);
        ctl.set_quality(0, 1);
        assert_eq!(ctl.fps.load(Relaxed), 1);
        assert_eq!(ctl.kbps.load(Relaxed), MIN_KBPS);
        ctl.set_quality(255, u32::MAX);
        assert_eq!(ctl.fps.load(Relaxed), MAX_FPS);
        assert_eq!(ctl.kbps.load(Relaxed), MAX_KBPS);
    }
}
