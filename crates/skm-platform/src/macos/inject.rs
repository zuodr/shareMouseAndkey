//! Injecting remote input into the local macOS session with `CGEventPost`.

use super::keymap::hid_to_keycode;
use crate::{Error, InputInjector, Result};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use skm_core::event::{InputEvent, MouseButton, WHEEL_DELTA};
use skm_core::keycode::{key, KeyCode, Modifiers};
use skm_core::screen::ScreenGeometry;
use std::collections::HashSet;

/// Wheel notches per `WHEEL_DELTA`. Windows reports 120 units per notch; macOS scroll
/// events are expressed in lines, so one notch becomes one line.
const LINES_PER_NOTCH: i32 = 1;

pub struct MacInjector {
    geometry: ScreenGeometry,
    origin: (i32, i32),
    /// Position this injector last placed the cursor at, in Core Graphics pixels.
    ///
    /// Tracked locally so incoming relative deltas become absolute warps, sidestepping
    /// the pointer acceleration curve that would otherwise desynchronise the machines.
    cursor: (i32, i32),
    held_keys: HashSet<KeyCode>,
    held_buttons: HashSet<MouseButton>,
}

impl MacInjector {
    pub fn new() -> Result<Self> {
        let geometry = super::screen_geometry()?;
        let origin = super::virtual_desktop_origin();
        Ok(Self {
            geometry,
            origin,
            cursor: (
                origin.0 + geometry.width / 2,
                origin.1 + geometry.height / 2,
            ),
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
        })
    }

    pub fn refresh_geometry(&mut self) -> Result<()> {
        self.geometry = super::screen_geometry()?;
        self.origin = super::virtual_desktop_origin();
        Ok(())
    }

    fn source() -> Result<CGEventSource> {
        // HIDSystemState makes injected events behave like hardware ones, which is what
        // lets them reach applications that filter synthetic input.
        CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| Error::PermissionDenied("could not create an event source".into()))
    }

    /// Whether a pointer button is currently held, which decides whether motion is a
    /// plain move or a drag.
    fn drag_button(&self) -> Option<MouseButton> {
        for b in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            if self.held_buttons.contains(&b) {
                return Some(b);
            }
        }
        None
    }

    fn post_mouse(&self, event_type: CGEventType, button: CGMouseButton) -> Result<()> {
        let source = Self::source()?;
        let point = CGPoint::new(self.cursor.0 as f64, self.cursor.1 as f64);
        let event = CGEvent::new_mouse_event(source, event_type, point, button)
            .map_err(|_| Error::Api("could not build a mouse event".into()))?;
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        // Clamp in desktop-local space, then shift back by the origin so displays
        // positioned above or left of the main one are addressed correctly.
        let (cx, cy) = self
            .geometry
            .clamp(x - self.origin.0, y - self.origin.1);
        self.cursor = (cx + self.origin.0, cy + self.origin.1);

        // A move while a button is down must be reported as a drag, or the target
        // application will not see the gesture as a drag at all.
        let (event_type, button) = match self.drag_button() {
            Some(MouseButton::Left) => (CGEventType::LeftMouseDragged, CGMouseButton::Left),
            Some(MouseButton::Right) => (CGEventType::RightMouseDragged, CGMouseButton::Right),
            Some(MouseButton::Middle) => (CGEventType::OtherMouseDragged, CGMouseButton::Center),
            _ => (CGEventType::MouseMoved, CGMouseButton::Left),
        };
        self.post_mouse(event_type, button)
    }

    /// Event type and CG button for a press or release.
    fn button_event(button: MouseButton, pressed: bool) -> (CGEventType, CGMouseButton, i64) {
        match button {
            MouseButton::Left if pressed => {
                (CGEventType::LeftMouseDown, CGMouseButton::Left, 0)
            }
            MouseButton::Left => (CGEventType::LeftMouseUp, CGMouseButton::Left, 0),
            MouseButton::Right if pressed => {
                (CGEventType::RightMouseDown, CGMouseButton::Right, 1)
            }
            MouseButton::Right => (CGEventType::RightMouseUp, CGMouseButton::Right, 1),
            MouseButton::Middle if pressed => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, 2)
            }
            MouseButton::Middle => (CGEventType::OtherMouseUp, CGMouseButton::Center, 2),
            // macOS has no dedicated thumb-button events; they are "other" buttons
            // distinguished by their button number.
            MouseButton::Back if pressed => (CGEventType::OtherMouseDown, CGMouseButton::Center, 3),
            MouseButton::Back => (CGEventType::OtherMouseUp, CGMouseButton::Center, 3),
            MouseButton::Forward if pressed => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, 4)
            }
            MouseButton::Forward => (CGEventType::OtherMouseUp, CGMouseButton::Center, 4),
        }
    }

    fn post_button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        let (event_type, cg_button, number) = Self::button_event(button, pressed);
        let source = Self::source()?;
        let point = CGPoint::new(self.cursor.0 as f64, self.cursor.1 as f64);
        let event = CGEvent::new_mouse_event(source, event_type, point, cg_button)
            .map_err(|_| Error::Api("could not build a mouse button event".into()))?;

        // The button number distinguishes the thumb buttons, which otherwise all arrive
        // as the same "other" button.
        event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, number);
        event.post(CGEventTapLocation::HID);

        if pressed {
            self.held_buttons.insert(button);
        } else {
            self.held_buttons.remove(&button);
        }
        Ok(())
    }

    fn post_key(&self, code: KeyCode, pressed: bool, mods: Modifiers) -> Result<()> {
        let Some(vk) = hid_to_keycode(code) else {
            tracing::debug!(usage = code.raw(), "no macOS key code for HID usage, dropping");
            return Ok(());
        };
        let source = Self::source()?;
        let event = CGEvent::new_keyboard_event(source, vk, pressed)
            .map_err(|_| Error::Api("could not build a keyboard event".into()))?;
        event.set_flags(flags_from_mods(mods));
        event.post(CGEventTapLocation::HID);
        Ok(())
    }
}

fn flags_from_mods(mods: Modifiers) -> CGEventFlags {
    let mut flags = CGEventFlags::CGEventFlagNull;
    if mods.intersects(Modifiers::ANY_SHIFT) {
        flags |= CGEventFlags::CGEventFlagShift;
    }
    if mods.intersects(Modifiers::ANY_CTRL) {
        flags |= CGEventFlags::CGEventFlagControl;
    }
    if mods.intersects(Modifiers::ANY_ALT) {
        flags |= CGEventFlags::CGEventFlagAlternate;
    }
    if mods.intersects(Modifiers::ANY_META) {
        flags |= CGEventFlags::CGEventFlagCommand;
    }
    if mods.contains(Modifiers::CAPS_LOCK) {
        flags |= CGEventFlags::CGEventFlagAlphaShift;
    }
    flags
}

impl InputInjector for MacInjector {
    fn inject(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::MouseMove { dx, dy } => {
                let (x, y) = (self.cursor.0 + dx, self.cursor.1 + dy);
                self.move_to(x, y)
            }
            InputEvent::MouseButton { button, pressed } => self.post_button(button, pressed),
            InputEvent::MouseWheel { dx, dy } => {
                let source = Self::source()?;
                // Wheel deltas arrive in Windows units; convert to whole lines.
                let lines_y = (dy / WHEEL_DELTA) * LINES_PER_NOTCH;
                let lines_x = (dx / WHEEL_DELTA) * LINES_PER_NOTCH;
                if lines_x == 0 && lines_y == 0 {
                    return Ok(());
                }
                let event = CGEvent::new_scroll_event(
                    source,
                    ScrollEventUnit::LINE,
                    2,
                    lines_y as i32,
                    lines_x as i32,
                    0,
                )
                .map_err(|_| Error::Api("could not build a scroll event".into()))?;
                event.post(CGEventTapLocation::HID);
                Ok(())
            }
            InputEvent::Key {
                code,
                pressed,
                repeat,
                mods,
            } => {
                self.post_key(code, pressed, mods)?;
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
        // Engine coordinates are 0-based within the desktop bounding box.
        self.move_to(x + self.origin.0, y + self.origin.1)
    }

    fn release_all(&mut self) -> Result<()> {
        let keys: Vec<KeyCode> = self.held_keys.drain().collect();
        for code in keys {
            // Best effort during teardown: a failure here must not stop the remaining
            // keys from being released.
            if let Err(e) = self.post_key(code, false, Modifiers::empty()) {
                tracing::warn!(error = %e, "could not release a held key");
            }
        }

        // WindowServer can keep modifier flags latched even when we never injected
        // those keys (a missed key-up, or a reconnect). Empty-flag key-ups reset it,
        // which is why tapping Win on the host used to "unlock" typing on the Mac.
        for code in [key::LEFT_CTRL, key::LEFT_META, key::LEFT_ALT, key::LEFT_SHIFT] {
            let _ = self.post_key(code, false, Modifiers::empty());
        }

        let buttons: Vec<MouseButton> = self.held_buttons.iter().copied().collect();
        for button in buttons {
            if let Err(e) = self.post_button(button, false) {
                tracing::warn!(error = %e, "could not release a held button");
            }
        }
        self.held_buttons.clear();
        Ok(())
    }
}
