//! Append-only audit log of incoming connection attempts and sessions on
//! this host (`audit.log`, JSON lines). Kept locally; never sent anywhere.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AuditEntry {
    /// Unix seconds.
    pub ts: u64,
    pub event: AuditEvent,
    pub peer_name: String,
    pub fingerprint: String,
    pub addr: String,
    pub detail: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuditEvent {
    AuthFailed,
    Locked,
    Denied,
    SessionStarted,
    SessionEnded,
    DeviceTrusted,
    DeviceRemoved,
    PasswordChanged,
    WakeSent,
}

const MAX_BYTES: u64 = 2 * 1024 * 1024;

pub struct AuditLog {
    path: Option<PathBuf>,
    recent: Mutex<Vec<AuditEntry>>,
}

impl AuditLog {
    /// `path = None` keeps entries in memory only (tests).
    pub fn open(path: Option<PathBuf>) -> Self {
        let recent = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| {
                s.lines()
                    .rev()
                    .take(200)
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect::<Vec<_>>()
            })
            .map(|mut v: Vec<AuditEntry>| {
                v.reverse();
                v
            })
            .unwrap_or_default();
        Self {
            path,
            recent: Mutex::new(recent),
        }
    }

    pub fn record(
        &self,
        event: AuditEvent,
        peer_name: &str,
        fingerprint: &str,
        addr: &str,
        detail: &str,
    ) {
        let e = AuditEntry {
            ts: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            event,
            peer_name: peer_name
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect(),
            fingerprint: fingerprint.to_string(),
            addr: addr.to_string(),
            detail: detail
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect(),
        };
        if let Some(p) = &self.path {
            // Simple rotation: keep one previous file.
            if std::fs::metadata(p).is_ok_and(|m| m.len() > MAX_BYTES) {
                let _ = std::fs::rename(p, p.with_extension("log.1"));
            }
            let line = serde_json::to_string(&e).unwrap_or_default();
            let r = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .and_then(|mut f| writeln!(f, "{line}"));
            if let Err(err) = r {
                tracing::warn!("audit log write failed: {err}");
            }
        }
        let mut r = self.recent.lock().unwrap();
        r.push(e);
        if r.len() > 200 {
            r.remove(0);
        }
    }

    /// Newest first.
    pub fn recent(&self, n: usize) -> Vec<AuditEntry> {
        self.recent
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(n)
            .cloned()
            .collect()
    }
}

/// `YYYY-MM-DD HH:MM` (UTC) without a date library.
pub fn format_utc(ts: u64) -> String {
    let days = (ts / 86_400) as i64;
    let secs = ts % 86_400;
    // Civil-from-days (H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        secs / 3600,
        secs / 60 % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(1_795_478_400), "2026-11-24 00:00");
        assert_eq!(format_utc(951_782_400 + 3_661), "2000-02-29 01:01");
    }

    #[test]
    fn persists() {
        let p = std::env::temp_dir().join(format!("nexus-audit-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let a = AuditLog::open(Some(p.clone()));
        a.record(
            AuditEvent::AuthFailed,
            "eve\n",
            "ff",
            "1.2.3.4:5",
            "wrong code",
        );
        a.record(AuditEvent::SessionStarted, "bob", "aa", "1.2.3.4:5", "code");
        let b = AuditLog::open(Some(p.clone()));
        let r = b.recent(10);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].event, AuditEvent::SessionStarted);
        assert_eq!(r[1].peer_name, "eve", "control characters stripped");
        std::fs::remove_file(p).unwrap();
    }
}
