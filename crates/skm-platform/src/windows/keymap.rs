//! Translation between Windows PS/2 Set 1 scan codes and USB HID usage ids.
//!
//! Scan codes are used rather than virtual-key codes because a scan code names a
//! *physical* key, unaffected by the active keyboard layout. `SendInput` can replay them
//! directly with `KEYEVENTF_SCANCODE`, so a key travels from a US keyboard to a machine
//! running an AZERTY layout and still lands on the same physical position.
//!
//! Extended keys (the ones prefixed with `0xE0` on the wire) are distinguished by the
//! `extended` flag; several scan codes mean different keys depending on it - `0x1C` is
//! Enter, but extended `0x1C` is the keypad's Enter.

use skm_core::keycode::{key, KeyCode};

/// Maps a Windows scan code to its HID usage, or `None` for keys with no HID equivalent.
pub fn scancode_to_hid(scancode: u16, extended: bool) -> Option<KeyCode> {
    let usage: u16 = if extended {
        match scancode {
            0x1C => 0x58, // Keypad Enter
            0x1D => 0xE4, // Right Ctrl
            0x35 => 0x54, // Keypad /
            0x37 => 0x46, // Print Screen
            0x38 => 0xE6, // Right Alt
            0x45 => 0x48, // Pause
            0x46 => 0x48, // Ctrl+Break maps onto Pause
            0x47 => 0x4A, // Home
            0x48 => 0x52, // Up
            0x49 => 0x4B, // Page Up
            0x4B => 0x50, // Left
            0x4D => 0x4F, // Right
            0x4F => 0x4D, // End
            0x50 => 0x51, // Down
            0x51 => 0x4E, // Page Down
            0x52 => 0x49, // Insert
            0x53 => 0x4C, // Delete
            0x5B => 0xE3, // Left Windows
            0x5C => 0xE7, // Right Windows
            0x5D => 0x65, // Application / Menu
            _ => return None,
        }
    } else {
        match scancode {
            0x01 => 0x29, // Escape
            0x02..=0x0A => 0x1E + (scancode - 0x02), // 1..9
            0x0B => 0x27, // 0
            0x0C => 0x2D, // -
            0x0D => 0x2E, // =
            0x0E => 0x2A, // Backspace
            0x0F => 0x2B, // Tab
            0x10 => 0x14, // Q
            0x11 => 0x1A, // W
            0x12 => 0x08, // E
            0x13 => 0x15, // R
            0x14 => 0x17, // T
            0x15 => 0x1C, // Y
            0x16 => 0x18, // U
            0x17 => 0x0C, // I
            0x18 => 0x12, // O
            0x19 => 0x13, // P
            0x1A => 0x2F, // [
            0x1B => 0x30, // ]
            0x1C => 0x28, // Enter
            0x1D => 0xE0, // Left Ctrl
            0x1E => 0x04, // A
            0x1F => 0x16, // S
            0x20 => 0x07, // D
            0x21 => 0x09, // F
            0x22 => 0x0A, // G
            0x23 => 0x0B, // H
            0x24 => 0x0D, // J
            0x25 => 0x0E, // K
            0x26 => 0x0F, // L
            0x27 => 0x33, // ;
            0x28 => 0x34, // '
            0x29 => 0x35, // `
            0x2A => 0xE1, // Left Shift
            0x2B => 0x31, // backslash
            0x2C => 0x1D, // Z
            0x2D => 0x1B, // X
            0x2E => 0x06, // C
            0x2F => 0x19, // V
            0x30 => 0x05, // B
            0x31 => 0x11, // N
            0x32 => 0x10, // M
            0x33 => 0x36, // ,
            0x34 => 0x37, // .
            0x35 => 0x38, // /
            0x36 => 0xE5, // Right Shift
            0x37 => 0x55, // Keypad *
            0x38 => 0xE2, // Left Alt
            0x39 => 0x2C, // Space
            0x3A => 0x39, // Caps Lock
            0x3B..=0x44 => 0x3A + (scancode - 0x3B), // F1..F10
            0x45 => 0x53, // Num Lock
            0x46 => 0x47, // Scroll Lock
            0x47 => 0x5F, // Keypad 7
            0x48 => 0x60, // Keypad 8
            0x49 => 0x61, // Keypad 9
            0x4A => 0x56, // Keypad -
            0x4B => 0x5C, // Keypad 4
            0x4C => 0x5D, // Keypad 5
            0x4D => 0x5E, // Keypad 6
            0x4E => 0x57, // Keypad +
            0x4F => 0x59, // Keypad 1
            0x50 => 0x5A, // Keypad 2
            0x51 => 0x5B, // Keypad 3
            0x52 => 0x62, // Keypad 0
            0x53 => 0x63, // Keypad .
            0x56 => 0x64, // Non-US backslash
            0x57 => 0x44, // F11
            0x58 => 0x45, // F12
            // Some drivers report Win without LLKHF_EXTENDED. If we drop those, the
            // key reaches Windows while the pointer is on another machine and opens
            // the Start menu; typing then goes to Start until Win is pressed again.
            0x5B => 0xE3, // Left Windows (non-extended report)
            0x5C => 0xE7, // Right Windows (non-extended report)
            0x5D => 0x65, // Application / Menu
            _ => return None,
        }
    };
    Some(KeyCode::new(usage))
}

/// Maps a HID usage back to the scan code and extended flag `SendInput` needs.
pub fn hid_to_scancode(code: KeyCode) -> Option<(u16, bool)> {
    let usage = code.raw();
    let pair: (u16, bool) = match usage {
        0x04 => (0x1E, false), // A
        0x05 => (0x30, false), // B
        0x06 => (0x2E, false), // C
        0x07 => (0x20, false), // D
        0x08 => (0x12, false), // E
        0x09 => (0x21, false), // F
        0x0A => (0x22, false), // G
        0x0B => (0x23, false), // H
        0x0C => (0x17, false), // I
        0x0D => (0x24, false), // J
        0x0E => (0x25, false), // K
        0x0F => (0x26, false), // L
        0x10 => (0x32, false), // M
        0x11 => (0x31, false), // N
        0x12 => (0x18, false), // O
        0x13 => (0x19, false), // P
        0x14 => (0x10, false), // Q
        0x15 => (0x13, false), // R
        0x16 => (0x1F, false), // S
        0x17 => (0x14, false), // T
        0x18 => (0x16, false), // U
        0x19 => (0x2F, false), // V
        0x1A => (0x11, false), // W
        0x1B => (0x2D, false), // X
        0x1C => (0x15, false), // Y
        0x1D => (0x2C, false), // Z
        0x1E..=0x26 => (0x02 + (usage - 0x1E), false), // 1..9
        0x27 => (0x0B, false), // 0
        0x28 => (0x1C, false), // Enter
        0x29 => (0x01, false), // Escape
        0x2A => (0x0E, false), // Backspace
        0x2B => (0x0F, false), // Tab
        0x2C => (0x39, false), // Space
        0x2D => (0x0C, false), // -
        0x2E => (0x0D, false), // =
        0x2F => (0x1A, false), // [
        0x30 => (0x1B, false), // ]
        0x31 => (0x2B, false), // backslash
        0x33 => (0x27, false), // ;
        0x34 => (0x28, false), // '
        0x35 => (0x29, false), // `
        0x36 => (0x33, false), // ,
        0x37 => (0x34, false), // .
        0x38 => (0x35, false), // /
        0x39 => (0x3A, false), // Caps Lock
        0x3A..=0x43 => (0x3B + (usage - 0x3A), false), // F1..F10
        0x44 => (0x57, false), // F11
        0x45 => (0x58, false), // F12
        0x46 => (0x37, true),  // Print Screen
        0x47 => (0x46, false), // Scroll Lock
        0x48 => (0x45, true),  // Pause
        0x49 => (0x52, true),  // Insert
        0x4A => (0x47, true),  // Home
        0x4B => (0x49, true),  // Page Up
        0x4C => (0x53, true),  // Delete
        0x4D => (0x4F, true),  // End
        0x4E => (0x51, true),  // Page Down
        0x4F => (0x4D, true),  // Right
        0x50 => (0x4B, true),  // Left
        0x51 => (0x50, true),  // Down
        0x52 => (0x48, true),  // Up
        0x53 => (0x45, false), // Num Lock
        0x54 => (0x35, true),  // Keypad /
        0x55 => (0x37, false), // Keypad *
        0x56 => (0x4A, false), // Keypad -
        0x57 => (0x4E, false), // Keypad +
        0x58 => (0x1C, true),  // Keypad Enter
        0x59 => (0x4F, false), // Keypad 1
        0x5A => (0x50, false), // Keypad 2
        0x5B => (0x51, false), // Keypad 3
        0x5C => (0x4B, false), // Keypad 4
        0x5D => (0x4C, false), // Keypad 5
        0x5E => (0x4D, false), // Keypad 6
        0x5F => (0x47, false), // Keypad 7
        0x60 => (0x48, false), // Keypad 8
        0x61 => (0x49, false), // Keypad 9
        0x62 => (0x52, false), // Keypad 0
        0x63 => (0x53, false), // Keypad .
        0x64 => (0x56, false), // Non-US backslash
        0x65 => (0x5D, true),  // Application / Menu
        0xE0 => (0x1D, false), // Left Ctrl
        0xE1 => (0x2A, false), // Left Shift
        0xE2 => (0x38, false), // Left Alt
        0xE3 => (0x5B, true),  // Left Windows
        0xE4 => (0x1D, true),  // Right Ctrl
        0xE5 => (0x36, false), // Right Shift
        0xE6 => (0x38, true),  // Right Alt
        0xE7 => (0x5C, true),  // Right Windows
        _ => return None,
    };
    Some(pair)
}

/// Fallback when the scan code is missing or unmapped. Uses the virtual-key code
/// from `KBDLLHOOKSTRUCT`, which is reliable for the Windows / Ctrl / Alt keys.
pub fn vk_to_hid(vk: u32) -> Option<KeyCode> {
    match vk {
        0xA2 => Some(key::LEFT_CTRL),   // VK_LCONTROL
        0xA3 => Some(key::RIGHT_CTRL),  // VK_RCONTROL
        0xA0 => Some(key::LEFT_SHIFT),  // VK_LSHIFT
        0xA1 => Some(key::RIGHT_SHIFT), // VK_RSHIFT
        0xA4 => Some(key::LEFT_ALT),    // VK_LMENU
        0xA5 => Some(key::RIGHT_ALT),   // VK_RMENU
        0x5B => Some(key::LEFT_META),   // VK_LWIN
        0x5C => Some(key::RIGHT_META),  // VK_RWIN
        0x5D => Some(KeyCode::new(0x65)), // VK_APPS
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skm_core::keycode::key;

    #[test]
    fn letters_and_modifiers_round_trip() {
        // Every key we can inject must map back to the scan code it came from.
        for usage in [0x04u16, 0x1D, 0x28, 0x2C, 0x3A, 0xE0, 0xE1, 0xE3, 0xE7] {
            let code = KeyCode::new(usage);
            let (sc, ext) = hid_to_scancode(code).expect("has a scan code");
            assert_eq!(
                scancode_to_hid(sc, ext),
                Some(code),
                "usage {usage:#04x} failed to round trip"
            );
        }
    }

    #[test]
    fn every_mappable_scancode_round_trips() {
        let mut checked = 0;
        for ext in [false, true] {
            for sc in 0x01u16..=0x5D {
                let Some(code) = scancode_to_hid(sc, ext) else {
                    continue;
                };
                // Pause has two scan codes mapping to it, so only assert the reverse
                // direction produces a scan code that maps back to the same key.
                if let Some((back_sc, back_ext)) = hid_to_scancode(code) {
                    assert_eq!(
                        scancode_to_hid(back_sc, back_ext),
                        Some(code),
                        "scan code {sc:#04x} ext={ext} broke the round trip"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 90, "expected a full keyboard, only checked {checked}");
    }

    #[test]
    fn the_extended_flag_distinguishes_colliding_scancodes() {
        // 0x1C is Enter, but extended 0x1C is the keypad's Enter.
        assert_eq!(scancode_to_hid(0x1C, false), Some(key::ENTER));
        assert_eq!(scancode_to_hid(0x1C, true), Some(KeyCode::new(0x58)));

        // 0x1D is left Ctrl, extended is right Ctrl.
        assert_eq!(scancode_to_hid(0x1D, false), Some(key::LEFT_CTRL));
        assert_eq!(scancode_to_hid(0x1D, true), Some(key::RIGHT_CTRL));

        // 0x45 is Num Lock, extended is Pause.
        assert_eq!(scancode_to_hid(0x45, false), Some(key::NUM_LOCK));
        assert_eq!(scancode_to_hid(0x45, true), Some(key::PAUSE));
    }

    #[test]
    fn arrow_keys_are_extended_not_keypad() {
        // Injecting Up must set the extended flag, otherwise it types keypad 8.
        assert_eq!(hid_to_scancode(key::UP), Some((0x48, true)));
        assert_eq!(hid_to_scancode(KeyCode::new(0x60)), Some((0x48, false)));
    }

    #[test]
    fn unknown_codes_are_reported_rather_than_guessed() {
        assert_eq!(scancode_to_hid(0xFF, false), None);
        assert_eq!(hid_to_scancode(KeyCode::new(0xFFF)), None);
    }

    #[test]
    fn windows_key_maps_with_or_without_the_extended_flag() {
        assert_eq!(scancode_to_hid(0x5B, true), Some(key::LEFT_META));
        assert_eq!(scancode_to_hid(0x5B, false), Some(key::LEFT_META));
        assert_eq!(scancode_to_hid(0x5C, true), Some(key::RIGHT_META));
        assert_eq!(scancode_to_hid(0x5C, false), Some(key::RIGHT_META));
        assert_eq!(vk_to_hid(0x5B), Some(key::LEFT_META));
        assert_eq!(vk_to_hid(0xA2), Some(key::LEFT_CTRL));
    }
}
