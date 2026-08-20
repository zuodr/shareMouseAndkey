//! Input event model shared by the capture and injection sides.

use crate::keycode::{KeyCode, Modifiers};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    /// Thumb button, "browser back" on most mice.
    Back,
    /// Thumb button, "browser forward" on most mice.
    Forward,
}

/// One notch of a conventional wheel, matching the Windows `WHEEL_DELTA` convention.
/// macOS reports continuous scroll deltas that are scaled onto the same unit.
pub const WHEEL_DELTA: i32 = 120;

/// A single input action.
///
/// Pointer motion is carried as a *relative* delta rather than an absolute position.
/// While a remote screen is active the local cursor is pinned, so the capture side has
/// no meaningful absolute position to report; deltas also sidestep mismatched
/// resolutions and DPI scaling between machines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    MouseMove {
        dx: i32,
        dy: i32,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    /// Wheel deltas in [`WHEEL_DELTA`] units. `dy > 0` scrolls up, `dx > 0` scrolls right.
    MouseWheel {
        dx: i32,
        dy: i32,
    },
    Key {
        code: KeyCode,
        pressed: bool,
        /// Whether this is an auto-repeat rather than a fresh press.
        repeat: bool,
        /// Full modifier state at the time of the event. Sent on every key event so a
        /// receiver that missed a key-up can resynchronise instead of latching a
        /// modifier down forever.
        mods: Modifiers,
    },
}

impl InputEvent {
    /// Whether this event should be coalesced with an adjacent one of the same kind.
    /// Only pointer motion is safe to merge; button and key events must not be lost.
    pub const fn is_coalescable(&self) -> bool {
        matches!(self, Self::MouseMove { .. })
    }
}

/// Merges consecutive pointer deltas so a burst of motion collapses into one packet.
///
/// A 1000 Hz gaming mouse produces up to 1000 motion events per second. Forwarding each
/// one individually wastes bandwidth and adds latency without adding precision, since
/// the receiver applies them to the same cursor anyway.
#[derive(Debug, Default)]
pub struct MotionAccumulator {
    dx: i32,
    dy: i32,
}

impl MotionAccumulator {
    pub const fn new() -> Self {
        Self { dx: 0, dy: 0 }
    }

    pub fn push(&mut self, dx: i32, dy: i32) {
        self.dx = self.dx.saturating_add(dx);
        self.dy = self.dy.saturating_add(dy);
    }

    pub const fn is_empty(&self) -> bool {
        self.dx == 0 && self.dy == 0
    }

    /// Drains the accumulated motion, returning `None` if nothing moved.
    pub fn take(&mut self) -> Option<InputEvent> {
        if self.is_empty() {
            return None;
        }
        let ev = InputEvent::MouseMove {
            dx: self.dx,
            dy: self.dy,
        };
        self.dx = 0;
        self.dy = 0;
        Some(ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keycode::key;

    #[test]
    fn accumulator_merges_and_drains() {
        let mut acc = MotionAccumulator::new();
        assert!(acc.take().is_none());

        acc.push(3, -2);
        acc.push(4, 5);
        assert_eq!(acc.take(), Some(InputEvent::MouseMove { dx: 7, dy: 3 }));
        // Draining resets, so a second take yields nothing.
        assert!(acc.take().is_none());
    }

    #[test]
    fn accumulator_reports_zero_net_motion_as_empty() {
        let mut acc = MotionAccumulator::new();
        acc.push(5, 0);
        acc.push(-5, 0);
        assert!(acc.take().is_none());
    }

    #[test]
    fn only_motion_coalesces() {
        assert!(InputEvent::MouseMove { dx: 1, dy: 1 }.is_coalescable());
        assert!(!InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true
        }
        .is_coalescable());
        assert!(!InputEvent::Key {
            code: key::A,
            pressed: true,
            repeat: false,
            mods: Modifiers::empty()
        }
        .is_coalescable());
    }
}
