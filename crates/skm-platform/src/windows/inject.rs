//! Injecting remote input into the local Windows session via `SendInput`.

use super::keymap::hid_to_scancode;
use crate::{Error, InputInjector, Result};
use skm_core::event::{InputEvent, MouseButton};
use skm_core::keycode::KeyCode;
use skm_core::screen::ScreenGeometry;
use std::collections::HashSet;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};

/// Thumb-button selectors passed through `MOUSEINPUT::mouseData`.
/// Fixed values in the Win32 ABI; declared here because the `windows` crate exposes
/// them under the window-message module rather than the input module.
const XBUTTON1: i32 = 0x0001;
const XBUTTON2: i32 = 0x0002;

/// The absolute-coordinate space `SendInput` expects: 0..=65535 across the desktop.
const ABSOLUTE_RANGE: i64 = 65535;

pub struct WindowsInjector {
    geometry: ScreenGeometry,
    /// Cursor position this injector believes it has set, in local desktop pixels.
    ///
    /// Tracked locally so incoming *relative* deltas can be converted into *absolute*
    /// moves. Replaying deltas directly would let the "Enhanced pointer precision"
    /// acceleration curve scale them, and the two machines' cursors would drift apart
    /// over a session.
    cursor: (i32, i32),
    held_keys: HashSet<KeyCode>,
    held_buttons: HashSet<MouseButton>,
}

impl WindowsInjector {
    pub fn new() -> Result<Self> {
        super::ensure_dpi_awareness();
        let geometry = super::screen_geometry()?;
        Ok(Self {
            geometry,
            cursor: (geometry.width / 2, geometry.height / 2),
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
        })
    }

    /// Refreshes cached bounds after a monitor change.
    pub fn refresh_geometry(&mut self) -> Result<()> {
        self.geometry = super::screen_geometry()?;
        self.cursor = self.geometry.clamp(self.cursor.0, self.cursor.1);
        Ok(())
    }

    pub fn geometry(&self) -> ScreenGeometry {
        self.geometry
    }

    /// Converts 0-based desktop-local pixels into the normalised absolute space
    /// `SendInput` uses with `MOUSEEVENTF_VIRTUALDESK`.
    fn to_absolute(&self, x: i32, y: i32) -> (i32, i32) {
        let w = (self.geometry.width as i64 - 1).max(1);
        let h = (self.geometry.height as i64 - 1).max(1);
        let nx = (x as i64 * ABSOLUTE_RANGE) / w;
        let ny = (y as i64 * ABSOLUTE_RANGE) / h;
        (nx as i32, ny as i32)
    }

    fn send(&self, inputs: &[INPUT]) -> Result<()> {
        // SAFETY: `inputs` is a valid slice of correctly initialised INPUT structures and
        // the size argument matches the type, as the API requires.
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            // The usual cause is UIPI: a normal-integrity process cannot inject into an
            // elevated foreground window. Reported distinctly so the UI can tell the
            // user to run elevated rather than showing a generic failure.
            return Err(Error::PermissionDenied(
                "SendInput was blocked, most likely by an elevated foreground window".into(),
            ));
        }
        Ok(())
    }

    fn mouse_input(&self, dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: super::SKM_INJECT_COOKIE,
                },
            },
        }
    }

    fn key_input(&self, scancode: u16, extended: bool, pressed: bool) -> INPUT {
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: scancode,
                    dwFlags: KEYBD_EVENT_FLAGS(flags.0),
                    time: 0,
                    dwExtraInfo: super::SKM_INJECT_COOKIE,
                },
            },
        }
    }

    fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        let (cx, cy) = self.geometry.clamp(x, y);
        self.cursor = (cx, cy);
        let (nx, ny) = self.to_absolute(cx, cy);
        let input = self.mouse_input(
            nx,
            ny,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        );
        self.send(&[input])
    }

    fn button_flags(button: MouseButton, pressed: bool) -> (MOUSE_EVENT_FLAGS, i32) {
        match button {
            MouseButton::Left if pressed => (MOUSEEVENTF_LEFTDOWN, 0),
            MouseButton::Left => (MOUSEEVENTF_LEFTUP, 0),
            MouseButton::Right if pressed => (MOUSEEVENTF_RIGHTDOWN, 0),
            MouseButton::Right => (MOUSEEVENTF_RIGHTUP, 0),
            MouseButton::Middle if pressed => (MOUSEEVENTF_MIDDLEDOWN, 0),
            MouseButton::Middle => (MOUSEEVENTF_MIDDLEUP, 0),
            MouseButton::Back if pressed => (MOUSEEVENTF_XDOWN, XBUTTON1),
            MouseButton::Back => (MOUSEEVENTF_XUP, XBUTTON1),
            MouseButton::Forward if pressed => (MOUSEEVENTF_XDOWN, XBUTTON2),
            MouseButton::Forward => (MOUSEEVENTF_XUP, XBUTTON2),
        }
    }
}

impl InputInjector for WindowsInjector {
    fn inject(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::MouseMove { dx, dy } => {
                let (x, y) = (self.cursor.0 + dx, self.cursor.1 + dy);
                self.move_to(x, y)
            }
            InputEvent::MouseButton { button, pressed } => {
                let (flags, data) = Self::button_flags(button, pressed);
                let input = self.mouse_input(0, 0, data, flags);
                self.send(&[input])?;
                if pressed {
                    self.held_buttons.insert(button);
                } else {
                    self.held_buttons.remove(&button);
                }
                Ok(())
            }
            InputEvent::MouseWheel { dx, dy } => {
                let mut inputs = Vec::with_capacity(2);
                if dy != 0 {
                    inputs.push(self.mouse_input(0, 0, dy, MOUSEEVENTF_WHEEL));
                }
                if dx != 0 {
                    inputs.push(self.mouse_input(0, 0, dx, MOUSEEVENTF_HWHEEL));
                }
                if inputs.is_empty() {
                    return Ok(());
                }
                self.send(&inputs)
            }
            InputEvent::Key {
                code,
                pressed,
                repeat,
                ..
            } => {
                let Some((scancode, extended)) = hid_to_scancode(code) else {
                    // An unmappable key is dropped rather than guessed at: injecting the
                    // wrong scan code would type a visible wrong character.
                    tracing::debug!(usage = code.raw(), "no scan code for HID usage, dropping");
                    return Ok(());
                };
                let input = self.key_input(scancode, extended, pressed);
                self.send(&[input])?;

                // Auto-repeat re-sends a press without an intervening release, so the key
                // stays in the held set either way.
                if pressed {
                    self.held_keys.insert(code);
                } else if !repeat {
                    self.held_keys.remove(&code);
                }
                Ok(())
            }
        }
    }

    fn warp_cursor(&mut self, x: i32, y: i32) -> Result<()> {
        self.move_to(x, y)
    }

    fn release_all(&mut self) -> Result<()> {
        let mut inputs = Vec::new();

        for code in self.held_keys.iter().copied() {
            if let Some((scancode, extended)) = hid_to_scancode(code) {
                inputs.push(self.key_input(scancode, extended, false));
            }
        }
        for button in self.held_buttons.iter().copied() {
            let (flags, data) = Self::button_flags(button, false);
            inputs.push(self.mouse_input(0, 0, data, flags));
        }

        self.held_keys.clear();
        self.held_buttons.clear();

        if inputs.is_empty() {
            return Ok(());
        }
        // Best effort: this runs during teardown, where returning an error would leave
        // the remaining keys held down on an unattended machine.
        if let Err(e) = self.send(&inputs) {
            tracing::warn!(error = %e, "failed to release all held input");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an injector without touching the real desktop, so the coordinate maths can
    /// be tested on a machine of any resolution.
    fn injector_with(width: i32, height: i32) -> WindowsInjector {
        WindowsInjector {
            geometry: ScreenGeometry::new(width, height),
            cursor: (0, 0),
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
        }
    }

    #[test]
    fn absolute_mapping_spans_the_full_range() {
        let inj = injector_with(1920, 1080);
        assert_eq!(inj.to_absolute(0, 0), (0, 0));

        let (nx, ny) = inj.to_absolute(1919, 1079);
        assert_eq!((nx, ny), (ABSOLUTE_RANGE as i32, ABSOLUTE_RANGE as i32));
    }

    #[test]
    fn absolute_mapping_is_resolution_independent() {
        // The same physical midpoint must normalise identically on both machines.
        let hd = injector_with(1920, 1080).to_absolute(960, 540);
        let uhd = injector_with(3840, 2160).to_absolute(1920, 1080);
        assert!(
            (hd.0 - uhd.0).abs() <= 20 && (hd.1 - uhd.1).abs() <= 20,
            "hd={hd:?} uhd={uhd:?}"
        );
    }

    #[test]
    fn relative_deltas_accumulate_onto_the_tracked_cursor() {
        let mut inj = injector_with(1920, 1080);
        inj.cursor = (100, 100);

        // Simulates inject() without issuing a real SendInput.
        let (x, y) = (inj.cursor.0 + 50, inj.cursor.1 - 30);
        let (cx, cy) = inj.geometry.clamp(x, y);
        inj.cursor = (cx, cy);

        assert_eq!(inj.cursor, (150, 70));
    }

    #[test]
    fn cursor_cannot_escape_the_desktop() {
        let inj = injector_with(1920, 1080);
        assert_eq!(inj.geometry.clamp(-500, 5000), (0, 1079));
    }

    #[test]
    fn release_all_clears_tracked_state() {
        let mut inj = injector_with(1920, 1080);
        inj.held_keys.insert(skm_core::keycode::key::LEFT_SHIFT);
        inj.held_buttons.insert(MouseButton::Left);

        // Sending fails outside a real session, but the tracked state must still clear -
        // otherwise a reconnect would believe keys are still down.
        let _ = inj.release_all();
        assert!(inj.held_keys.is_empty());
        assert!(inj.held_buttons.is_empty());
    }

    #[test]
    fn xbuttons_map_to_distinct_thumb_buttons() {
        let (_, back) = WindowsInjector::button_flags(MouseButton::Back, true);
        let (_, fwd) = WindowsInjector::button_flags(MouseButton::Forward, true);
        assert_ne!(back, fwd, "thumb buttons must not collapse onto each other");
    }
}
