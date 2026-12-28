//! Text clipboard synchronisation, used by both sides of a session.
//!
//! The OS clipboard has no portable change notification, so a thread polls
//! it. Only changes made *during* the session are reported: whatever was
//! copied before stays private.

use anyhow::{Result, anyhow};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

/// Longer texts are not synchronised (bytes).
pub const MAX_CLIPBOARD: usize = 512 * 1024;
const POLL: Duration = Duration::from_millis(300);

pub trait ClipboardBackend {
    /// Current text, or `None` if there is none (or it can't be read now).
    fn get(&mut self) -> Option<String>;
    fn set(&mut self, text: &str) -> Result<()>;
}

pub type ClipboardFn = dyn Fn() -> Result<Box<dyn ClipboardBackend>> + Send + Sync;

struct OsClipboard(arboard::Clipboard);

impl ClipboardBackend for OsClipboard {
    fn get(&mut self) -> Option<String> {
        self.0.get_text().ok()
    }
    fn set(&mut self, text: &str) -> Result<()> {
        self.0.set_text(text).map_err(|e| anyhow!("{e}"))
    }
}

/// The real OS clipboard.
pub fn os() -> Arc<ClipboardFn> {
    Arc::new(|| {
        let c = arboard::Clipboard::new().map_err(|e| anyhow!("{e}"))?;
        Ok(Box::new(OsClipboard(c)) as Box<dyn ClipboardBackend>)
    })
}

/// A running sync thread. Stops when dropped.
pub struct ClipboardSync {
    tx: Sender<String>,
}

impl ClipboardSync {
    /// `on_change` is called with every new local text.
    pub fn start(factory: Arc<ClipboardFn>, on_change: impl Fn(String) + Send + 'static) -> Self {
        let (tx, rx) = channel::<String>();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let mut cb = match factory() {
                    Ok(c) => c,
                    Err(e) => return tracing::warn!("clipboard unavailable: {e:#}"),
                };
                let mut last = cb.get();
                loop {
                    match rx.recv_timeout(POLL) {
                        Ok(text) => {
                            if let Err(e) = cb.set(&text) {
                                tracing::warn!("setting the clipboard: {e:#}");
                                continue;
                            }
                            // Read back: the OS may normalise the text, and
                            // that must not look like a local change.
                            last = cb.get().or(Some(text));
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            let cur = cb.get();
                            if cur.is_none() || cur == last {
                                continue;
                            }
                            last = cur;
                            match &last {
                                Some(t) if t.is_empty() => {}
                                Some(t) if t.len() > MAX_CLIPBOARD => {
                                    tracing::info!("clipboard text too long, not shared")
                                }
                                Some(t) => on_change(t.clone()),
                                None => {}
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .expect("spawning clipboard thread");
        Self { tx }
    }

    /// Apply text received from the peer.
    pub fn set(&self, text: String) {
        if text.len() <= MAX_CLIPBOARD {
            let _ = self.tx.send(text);
        }
    }
}

/// In-memory clipboard shared by all clones (tests, self-test).
#[derive(Clone, Default)]
pub struct MemoryClipboard(pub Arc<std::sync::Mutex<String>>);

impl MemoryClipboard {
    pub fn factory(&self) -> Arc<ClipboardFn> {
        let me = self.clone();
        Arc::new(move || Ok(Box::new(me.clone()) as Box<dyn ClipboardBackend>))
    }
    pub fn text(&self) -> String {
        self.0.lock().unwrap().clone()
    }
    pub fn copy(&self, text: &str) {
        *self.0.lock().unwrap() = text.into();
    }
}

impl ClipboardBackend for MemoryClipboard {
    fn get(&mut self) -> Option<String> {
        Some(self.text())
    }
    fn set(&mut self, text: &str) -> Result<()> {
        self.copy(text);
        Ok(())
    }
}
