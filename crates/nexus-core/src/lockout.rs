//! Brute-force protection for host authentication.
//!
//! Global (not per source address): addresses are free to change, and the
//! code space only matters if guesses are rate-limited overall.

use std::time::{Duration, Instant};

pub const FREE_ATTEMPTS: u32 = 5;
const BASE: Duration = Duration::from_secs(30);
const MAX: Duration = Duration::from_secs(3600);

#[derive(Debug, Default)]
pub struct Lockout {
    failures: u32,
    locked_until: Option<Instant>,
}

impl Lockout {
    /// Remaining lock time, if locked.
    pub fn check(&self, now: Instant) -> Option<Duration> {
        self.locked_until
            .and_then(|t| t.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    /// Record a failed attempt; returns the lock duration if now locked.
    pub fn fail(&mut self, now: Instant) -> Option<Duration> {
        self.failures += 1;
        if self.failures < FREE_ATTEMPTS {
            return None;
        }
        let exp = (self.failures - FREE_ATTEMPTS).min(16);
        let d = BASE.saturating_mul(1 << exp).min(MAX);
        self.locked_until = Some(now + d);
        Some(d)
    }

    pub fn succeed(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escalates() {
        let mut l = Lockout::default();
        let t = Instant::now();
        for _ in 0..4 {
            assert_eq!(l.fail(t), None);
        }
        assert_eq!(l.fail(t), Some(Duration::from_secs(30)));
        assert!(l.check(t).is_some());
        assert_eq!(l.fail(t), Some(Duration::from_secs(60)));
        assert!(l.check(t + Duration::from_secs(61)).is_none());
        for _ in 0..20 {
            l.fail(t);
        }
        assert_eq!(l.check(t), Some(MAX));
        l.succeed();
        assert!(l.check(t).is_none());
    }
}
