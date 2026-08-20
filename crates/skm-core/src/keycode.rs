//! Platform-neutral key representation.
//!
//! Wire format uses **USB HID Usage IDs (Keyboard/Keypad Page 0x07)** rather than
//! platform virtual-key codes. HID usages identify a *physical* key position and are
//! independent of the active keyboard layout, so a shortcut pressed on a US layout
//! lands on the same physical key of an AZERTY target. Virtual-key codes would not
//! survive that translation.

use serde::{Deserialize, Serialize};

/// A single key identified by its USB HID usage id (page 0x07).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(transparent)]
pub struct KeyCode(pub u16);

impl KeyCode {
    pub const fn new(usage: u16) -> Self {
        Self(usage)
    }

    pub const fn raw(self) -> u16 {
        self.0
    }

    /// Modifier keys occupy the contiguous range 0xE0..=0xE7 in the HID keyboard page.
    pub const fn is_modifier(self) -> bool {
        self.0 >= 0xE0 && self.0 <= 0xE7
    }

    /// The modifier bit this key contributes, if it is a modifier key.
    pub const fn modifier_bit(self) -> Option<Modifiers> {
        match self.0 {
            0xE0 => Some(Modifiers::LEFT_CTRL),
            0xE1 => Some(Modifiers::LEFT_SHIFT),
            0xE2 => Some(Modifiers::LEFT_ALT),
            0xE3 => Some(Modifiers::LEFT_META),
            0xE4 => Some(Modifiers::RIGHT_CTRL),
            0xE5 => Some(Modifiers::RIGHT_SHIFT),
            0xE6 => Some(Modifiers::RIGHT_ALT),
            0xE7 => Some(Modifiers::RIGHT_META),
            _ => None,
        }
    }
}

/// HID keyboard usage constants. Only the subset the input layer needs by name.
pub mod key {
    use super::KeyCode;

    pub const A: KeyCode = KeyCode(0x04);
    pub const B: KeyCode = KeyCode(0x05);
    pub const C: KeyCode = KeyCode(0x06);
    pub const D: KeyCode = KeyCode(0x07);
    pub const V: KeyCode = KeyCode(0x19);
    pub const X: KeyCode = KeyCode(0x1B);
    pub const Z: KeyCode = KeyCode(0x1D);
    pub const ENTER: KeyCode = KeyCode(0x28);
    pub const ESCAPE: KeyCode = KeyCode(0x29);
    pub const BACKSPACE: KeyCode = KeyCode(0x2A);
    pub const TAB: KeyCode = KeyCode(0x2B);
    pub const SPACE: KeyCode = KeyCode(0x2C);
    pub const CAPS_LOCK: KeyCode = KeyCode(0x39);
    pub const F1: KeyCode = KeyCode(0x3A);
    pub const F12: KeyCode = KeyCode(0x45);
    pub const PRINT_SCREEN: KeyCode = KeyCode(0x46);
    pub const SCROLL_LOCK: KeyCode = KeyCode(0x47);
    pub const PAUSE: KeyCode = KeyCode(0x48);
    pub const INSERT: KeyCode = KeyCode(0x49);
    pub const HOME: KeyCode = KeyCode(0x4A);
    pub const PAGE_UP: KeyCode = KeyCode(0x4B);
    pub const DELETE: KeyCode = KeyCode(0x4C);
    pub const END: KeyCode = KeyCode(0x4D);
    pub const PAGE_DOWN: KeyCode = KeyCode(0x4E);
    pub const RIGHT: KeyCode = KeyCode(0x4F);
    pub const LEFT: KeyCode = KeyCode(0x50);
    pub const DOWN: KeyCode = KeyCode(0x51);
    pub const UP: KeyCode = KeyCode(0x52);
    pub const NUM_LOCK: KeyCode = KeyCode(0x53);

    pub const LEFT_CTRL: KeyCode = KeyCode(0xE0);
    pub const LEFT_SHIFT: KeyCode = KeyCode(0xE1);
    pub const LEFT_ALT: KeyCode = KeyCode(0xE2);
    pub const LEFT_META: KeyCode = KeyCode(0xE3);
    pub const RIGHT_CTRL: KeyCode = KeyCode(0xE4);
    pub const RIGHT_SHIFT: KeyCode = KeyCode(0xE5);
    pub const RIGHT_ALT: KeyCode = KeyCode(0xE6);
    pub const RIGHT_META: KeyCode = KeyCode(0xE7);
}

bitflags::bitflags! {
    /// Modifier state carried alongside key events so the receiver can resynchronise
    /// even if it missed an individual key-up (e.g. the user alt-tabbed away).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct Modifiers: u16 {
        const LEFT_CTRL   = 1 << 0;
        const LEFT_SHIFT  = 1 << 1;
        const LEFT_ALT    = 1 << 2;
        const LEFT_META   = 1 << 3;
        const RIGHT_CTRL  = 1 << 4;
        const RIGHT_SHIFT = 1 << 5;
        const RIGHT_ALT   = 1 << 6;
        const RIGHT_META  = 1 << 7;
        const CAPS_LOCK   = 1 << 8;
        const NUM_LOCK    = 1 << 9;

        const ANY_CTRL  = Self::LEFT_CTRL.bits()  | Self::RIGHT_CTRL.bits();
        const ANY_SHIFT = Self::LEFT_SHIFT.bits() | Self::RIGHT_SHIFT.bits();
        const ANY_ALT   = Self::LEFT_ALT.bits()   | Self::RIGHT_ALT.bits();
        const ANY_META  = Self::LEFT_META.bits()  | Self::RIGHT_META.bits();
    }
}

/// How the `Ctrl` and `Meta` (Win/Command) keys are translated when an event crosses
/// between a Windows and a macOS machine.
///
/// macOS uses `Cmd+C` where Windows uses `Ctrl+C`. Without translation, copy/paste —
/// the primary use case for this product — breaks on every screen transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ModifierMapping {
    /// Forward modifiers untouched.
    Passthrough,
    /// Swap Ctrl and Meta. This is what makes `Cmd+C` on a Mac keyboard arrive as
    /// `Ctrl+C` on a Windows target, and vice versa.
    #[default]
    SwapCtrlMeta,
}

impl ModifierMapping {
    /// Translate a single key code for delivery to a target using this mapping.
    pub fn apply(self, code: KeyCode) -> KeyCode {
        match self {
            Self::Passthrough => code,
            Self::SwapCtrlMeta => match code {
                key::LEFT_CTRL => key::LEFT_META,
                key::LEFT_META => key::LEFT_CTRL,
                key::RIGHT_CTRL => key::RIGHT_META,
                key::RIGHT_META => key::RIGHT_CTRL,
                other => other,
            },
        }
    }

    /// Translate a whole modifier set consistently with [`Self::apply`].
    pub fn apply_modifiers(self, mods: Modifiers) -> Modifiers {
        match self {
            Self::Passthrough => mods,
            Self::SwapCtrlMeta => {
                let mut out = mods;
                out.set(Modifiers::LEFT_CTRL, mods.contains(Modifiers::LEFT_META));
                out.set(Modifiers::LEFT_META, mods.contains(Modifiers::LEFT_CTRL));
                out.set(Modifiers::RIGHT_CTRL, mods.contains(Modifiers::RIGHT_META));
                out.set(Modifiers::RIGHT_META, mods.contains(Modifiers::RIGHT_CTRL));
                out
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_range_is_recognised() {
        assert!(key::LEFT_CTRL.is_modifier());
        assert!(key::RIGHT_META.is_modifier());
        assert!(!key::A.is_modifier());
    }

    #[test]
    fn swap_maps_cmd_c_to_ctrl_c() {
        let m = ModifierMapping::SwapCtrlMeta;
        assert_eq!(m.apply(key::LEFT_META), key::LEFT_CTRL);
        assert_eq!(m.apply(key::LEFT_CTRL), key::LEFT_META);
        // Non-modifier keys must pass through untouched.
        assert_eq!(m.apply(key::C), key::C);
    }

    #[test]
    fn swap_is_its_own_inverse_for_modifier_sets() {
        let m = ModifierMapping::SwapCtrlMeta;
        let original = Modifiers::LEFT_META | Modifiers::LEFT_SHIFT;
        assert_eq!(m.apply_modifiers(m.apply_modifiers(original)), original);
    }

    #[test]
    fn swap_preserves_unrelated_modifiers() {
        let m = ModifierMapping::SwapCtrlMeta;
        let out = m.apply_modifiers(Modifiers::LEFT_META | Modifiers::LEFT_SHIFT);
        assert!(out.contains(Modifiers::LEFT_CTRL));
        assert!(out.contains(Modifiers::LEFT_SHIFT));
        assert!(!out.contains(Modifiers::LEFT_META));
    }
}
