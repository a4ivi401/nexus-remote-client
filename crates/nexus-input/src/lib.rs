//! Input injection on the host.
//!
//! Pointer and wheel go through `enigo`. Keys are injected by physical
//! position: macOS via `CGEvent` keycodes (enigo `raw`), Windows via
//! `SendInput` with scan codes (so the *host's* layout decides the
//! character, exactly like a local keyboard).

pub mod keymap;

use anyhow::{Result, anyhow};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Mouse, Settings};
use nexus_proto::p2p::{Input, MouseButton};
use std::collections::HashSet;

/// Target display rectangle in OS input coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// Map normalized `0..=65535` coordinates into this rectangle.
    pub fn denormalize(&self, x: u16, y: u16) -> (i32, i32) {
        let px = self.x + (x as i64 * (self.width.max(1) as i64 - 1) / 65535) as i32;
        let py = self.y + (y as i64 * (self.height.max(1) as i64 - 1) / 65535) as i32;
        (px, py)
    }
}

/// Something that can apply viewer input. Implemented by [`OsInjector`] and
/// by test doubles. Not `Send` — run it on a dedicated thread.
pub trait Injector {
    fn apply(&mut self, ev: &Input, target: Rect) -> Result<()>;
}

pub struct OsInjector {
    enigo: Enigo,
    held_keys: HashSet<u16>,
    held_buttons: HashSet<MouseButtonKey>,
    wheel_acc: (i32, i32),
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct MouseButtonKey(u8);

impl OsInjector {
    pub fn new() -> Result<Self> {
        let enigo = Enigo::new(&Settings::default())
            .map_err(|e| anyhow!("input injection unavailable: {e}"))?;
        Ok(Self {
            enigo,
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            wheel_acc: (0, 0),
        })
    }

    fn key(&mut self, usage: u16, down: bool) -> Result<()> {
        if down {
            self.held_keys.insert(usage);
        } else {
            self.held_keys.remove(&usage);
        }
        platform_key(&mut self.enigo, usage, down)
    }

    fn button(&mut self, b: MouseButton, down: bool) -> Result<()> {
        let (eb, k) = match b {
            MouseButton::Left => (Button::Left, 0),
            MouseButton::Right => (Button::Right, 1),
            MouseButton::Middle => (Button::Middle, 2),
            MouseButton::Back => (Button::Back, 3),
            MouseButton::Forward => (Button::Forward, 4),
        };
        if down {
            self.held_buttons.insert(MouseButtonKey(k));
        } else {
            self.held_buttons.remove(&MouseButtonKey(k));
        }
        let dir = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        self.enigo.button(eb, dir).map_err(|e| anyhow!("{e}"))
    }

    fn release_all(&mut self) -> Result<()> {
        for k in self.held_keys.clone() {
            let _ = self.key(k, false);
        }
        for MouseButtonKey(k) in self.held_buttons.clone() {
            let b = [
                MouseButton::Left,
                MouseButton::Right,
                MouseButton::Middle,
                MouseButton::Back,
                MouseButton::Forward,
            ][k as usize];
            let _ = self.button(b, false);
        }
        Ok(())
    }
}

impl Injector for OsInjector {
    fn apply(&mut self, ev: &Input, target: Rect) -> Result<()> {
        match ev {
            Input::Key { usage, down } => self.key(*usage, *down),
            Input::Text { text } => {
                use enigo::Keyboard;
                self.enigo.text(text).map_err(|e| anyhow!("{e}"))
            }
            Input::Button { button, down } => self.button(*button, *down),
            Input::MoveAbs { x, y } => {
                let (px, py) = target.denormalize(*x, *y);
                self.enigo
                    .move_mouse(px, py, Coordinate::Abs)
                    .map_err(|e| anyhow!("{e}"))
            }
            Input::Wheel { dx, dy } => {
                // Accumulate 1/120 notches; enigo scrolls in whole notches and
                // uses "positive = down/right", the opposite of WHEEL_DELTA.
                self.wheel_acc.0 += *dx as i32;
                self.wheel_acc.1 += *dy as i32;
                let (nx, ny) = (self.wheel_acc.0 / 120, self.wheel_acc.1 / 120);
                self.wheel_acc.0 -= nx * 120;
                self.wheel_acc.1 -= ny * 120;
                if ny != 0 {
                    self.enigo
                        .scroll(-ny, Axis::Vertical)
                        .map_err(|e| anyhow!("{e}"))?;
                }
                if nx != 0 {
                    self.enigo
                        .scroll(nx, Axis::Horizontal)
                        .map_err(|e| anyhow!("{e}"))?;
                }
                Ok(())
            }
            Input::Special { key } => {
                tracing::warn!(
                    "special key {key:?} requires the system service (not yet available)"
                );
                Ok(())
            }
            Input::ReleaseAll => self.release_all(),
        }
    }
}

impl Drop for OsInjector {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

#[cfg(target_os = "macos")]
fn platform_key(enigo: &mut Enigo, usage: u16, down: bool) -> Result<()> {
    use enigo::Keyboard;
    let Some(code) = keymap::hid_to_mac(usage) else {
        tracing::debug!("no macOS keycode for HID usage {usage:#x}");
        return Ok(());
    };
    let dir = if down {
        Direction::Press
    } else {
        Direction::Release
    };
    enigo.raw(code, dir).map_err(|e| anyhow!("{e}"))
}

#[cfg(windows)]
fn platform_key(_enigo: &mut Enigo, usage: u16, down: bool) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, SendInput, VIRTUAL_KEY,
    };
    let Some(scan) = keymap::hid_to_win_scan(usage) else {
        tracing::debug!("no Windows scan code for HID usage {usage:#x}");
        return Ok(());
    };
    let mut flags: KEYBD_EVENT_FLAGS = KEYEVENTF_SCANCODE;
    if scan >> 8 == 0xE0 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan & 0xFF,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: `input` is a fully initialized INPUT and the size matches.
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent != 1 {
        return Err(anyhow!(
            "SendInput rejected the key event (blocked by UIPI/secure desktop?)"
        ));
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn platform_key(enigo: &mut Enigo, usage: u16, down: bool) -> Result<()> {
    // Linux/X11: evdev keycode = scan code + 8 for the non-extended set.
    use enigo::Keyboard;
    let Some(scan) = keymap::hid_to_win_scan(usage) else {
        return Ok(());
    };
    let dir = if down {
        Direction::Press
    } else {
        Direction::Release
    };
    let code = if scan >> 8 == 0xE0 {
        return Ok(());
    } else {
        scan + 8
    };
    enigo.raw(code, dir).map_err(|e| anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denormalize_edges() {
        let r = Rect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(r.denormalize(0, 0), (-1920, 0));
        assert_eq!(r.denormalize(65535, 65535), (-1, 1079));
        assert_eq!(r.denormalize(32768, 32768).1, 539);
    }
}
