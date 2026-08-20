//! Translation between macOS virtual key codes and USB HID usage ids.
//!
//! Apple's virtual key codes (`kVK_*`) are a layout-independent hardware numbering that
//! shares nothing with the PS/2 scan codes used on Windows - `A` is `0x00`, `S` is
//! `0x01`. Both platforms therefore map onto HID usages, which is what travels on the
//! wire, so a key pressed on either machine lands on the same physical key of the other.

use skm_core::keycode::KeyCode;

/// Maps a macOS virtual key code to its HID usage.
pub fn keycode_to_hid(vk: u16) -> Option<KeyCode> {
    let usage: u16 = match vk {
        // Letters, in Apple's characteristic order.
        0x00 => 0x04, // A
        0x0B => 0x05, // B
        0x08 => 0x06, // C
        0x02 => 0x07, // D
        0x0E => 0x08, // E
        0x03 => 0x09, // F
        0x05 => 0x0A, // G
        0x04 => 0x0B, // H
        0x22 => 0x0C, // I
        0x26 => 0x0D, // J
        0x28 => 0x0E, // K
        0x25 => 0x0F, // L
        0x2E => 0x10, // M
        0x2D => 0x11, // N
        0x1F => 0x12, // O
        0x23 => 0x13, // P
        0x0C => 0x14, // Q
        0x0F => 0x15, // R
        0x01 => 0x16, // S
        0x11 => 0x17, // T
        0x20 => 0x18, // U
        0x09 => 0x19, // V
        0x0D => 0x1A, // W
        0x07 => 0x1B, // X
        0x10 => 0x1C, // Y
        0x06 => 0x1D, // Z

        // Digit row.
        0x12 => 0x1E, // 1
        0x13 => 0x1F, // 2
        0x14 => 0x20, // 3
        0x15 => 0x21, // 4
        0x17 => 0x22, // 5
        0x16 => 0x23, // 6
        0x1A => 0x24, // 7
        0x1C => 0x25, // 8
        0x19 => 0x26, // 9
        0x1D => 0x27, // 0

        0x24 => 0x28, // Return
        0x35 => 0x29, // Escape
        0x33 => 0x2A, // Delete (Backspace)
        0x30 => 0x2B, // Tab
        0x31 => 0x2C, // Space
        0x1B => 0x2D, // -
        0x18 => 0x2E, // =
        0x21 => 0x2F, // [
        0x1E => 0x30, // ]
        0x2A => 0x31, // backslash
        0x29 => 0x33, // ;
        0x27 => 0x34, // '
        0x32 => 0x35, // `
        0x2B => 0x36, // ,
        0x2F => 0x37, // .
        0x2C => 0x38, // /
        0x39 => 0x39, // Caps Lock

        // Function keys are scattered rather than contiguous.
        0x7A => 0x3A, // F1
        0x78 => 0x3B, // F2
        0x63 => 0x3C, // F3
        0x76 => 0x3D, // F4
        0x60 => 0x3E, // F5
        0x61 => 0x3F, // F6
        0x62 => 0x40, // F7
        0x64 => 0x41, // F8
        0x65 => 0x42, // F9
        0x6D => 0x43, // F10
        0x67 => 0x44, // F11
        0x6F => 0x45, // F12
        0x69 => 0x68, // F13
        0x6B => 0x69, // F14
        0x71 => 0x6A, // F15
        0x6A => 0x6B, // F16
        0x40 => 0x6C, // F17
        0x4F => 0x6D, // F18
        0x50 => 0x6E, // F19
        0x5A => 0x6F, // F20

        0x72 => 0x49, // Help, which occupies the Insert position
        0x73 => 0x4A, // Home
        0x74 => 0x4B, // Page Up
        0x75 => 0x4C, // Forward Delete
        0x77 => 0x4D, // End
        0x79 => 0x4E, // Page Down
        0x7C => 0x4F, // Right
        0x7B => 0x50, // Left
        0x7D => 0x51, // Down
        0x7E => 0x52, // Up

        // Keypad.
        0x47 => 0x53, // Clear, in the Num Lock position
        0x4B => 0x54, // Keypad /
        0x43 => 0x55, // Keypad *
        0x4E => 0x56, // Keypad -
        0x45 => 0x57, // Keypad +
        0x4C => 0x58, // Keypad Enter
        0x53 => 0x59, // Keypad 1
        0x54 => 0x5A, // Keypad 2
        0x55 => 0x5B, // Keypad 3
        0x56 => 0x5C, // Keypad 4
        0x57 => 0x5D, // Keypad 5
        0x58 => 0x5E, // Keypad 6
        0x59 => 0x5F, // Keypad 7
        0x5B => 0x60, // Keypad 8
        0x5C => 0x61, // Keypad 9
        0x52 => 0x62, // Keypad 0
        0x41 => 0x63, // Keypad .
        0x51 => 0x67, // Keypad =

        0x0A => 0x64, // ISO Section, the non-US backslash

        // Modifiers. Command maps onto the HID "GUI" usage, the same position the
        // Windows key occupies on a PC keyboard.
        0x3B => 0xE0, // Control
        0x38 => 0xE1, // Shift
        0x3A => 0xE2, // Option
        0x37 => 0xE3, // Command
        0x3E => 0xE4, // Right Control
        0x3C => 0xE5, // Right Shift
        0x3D => 0xE6, // Right Option
        0x36 => 0xE7, // Right Command

        _ => return None,
    };
    Some(KeyCode::new(usage))
}

/// Maps a HID usage back to the macOS virtual key code needed for injection.
pub fn hid_to_keycode(code: KeyCode) -> Option<u16> {
    let vk: u16 = match code.raw() {
        0x04 => 0x00, // A
        0x05 => 0x0B, // B
        0x06 => 0x08, // C
        0x07 => 0x02, // D
        0x08 => 0x0E, // E
        0x09 => 0x03, // F
        0x0A => 0x05, // G
        0x0B => 0x04, // H
        0x0C => 0x22, // I
        0x0D => 0x26, // J
        0x0E => 0x28, // K
        0x0F => 0x25, // L
        0x10 => 0x2E, // M
        0x11 => 0x2D, // N
        0x12 => 0x1F, // O
        0x13 => 0x23, // P
        0x14 => 0x0C, // Q
        0x15 => 0x0F, // R
        0x16 => 0x01, // S
        0x17 => 0x11, // T
        0x18 => 0x20, // U
        0x19 => 0x09, // V
        0x1A => 0x0D, // W
        0x1B => 0x07, // X
        0x1C => 0x10, // Y
        0x1D => 0x06, // Z

        0x1E => 0x12, // 1
        0x1F => 0x13, // 2
        0x20 => 0x14, // 3
        0x21 => 0x15, // 4
        0x22 => 0x17, // 5
        0x23 => 0x16, // 6
        0x24 => 0x1A, // 7
        0x25 => 0x1C, // 8
        0x26 => 0x19, // 9
        0x27 => 0x1D, // 0

        0x28 => 0x24, // Return
        0x29 => 0x35, // Escape
        0x2A => 0x33, // Backspace
        0x2B => 0x30, // Tab
        0x2C => 0x31, // Space
        0x2D => 0x1B, // -
        0x2E => 0x18, // =
        0x2F => 0x21, // [
        0x30 => 0x1E, // ]
        0x31 => 0x2A, // backslash
        0x33 => 0x29, // ;
        0x34 => 0x27, // '
        0x35 => 0x32, // `
        0x36 => 0x2B, // ,
        0x37 => 0x2F, // .
        0x38 => 0x2C, // /
        0x39 => 0x39, // Caps Lock

        0x3A => 0x7A, // F1
        0x3B => 0x78, // F2
        0x3C => 0x63, // F3
        0x3D => 0x76, // F4
        0x3E => 0x60, // F5
        0x3F => 0x61, // F6
        0x40 => 0x62, // F7
        0x41 => 0x64, // F8
        0x42 => 0x65, // F9
        0x43 => 0x6D, // F10
        0x44 => 0x67, // F11
        0x45 => 0x6F, // F12
        0x68 => 0x69, // F13
        0x69 => 0x6B, // F14
        0x6A => 0x71, // F15
        0x6B => 0x6A, // F16
        0x6C => 0x40, // F17
        0x6D => 0x4F, // F18
        0x6E => 0x50, // F19
        0x6F => 0x5A, // F20

        0x49 => 0x72, // Insert / Help
        0x4A => 0x73, // Home
        0x4B => 0x74, // Page Up
        0x4C => 0x75, // Forward Delete
        0x4D => 0x77, // End
        0x4E => 0x79, // Page Down
        0x4F => 0x7C, // Right
        0x50 => 0x7B, // Left
        0x51 => 0x7D, // Down
        0x52 => 0x7E, // Up

        0x53 => 0x47, // Num Lock / Clear
        0x54 => 0x4B, // Keypad /
        0x55 => 0x43, // Keypad *
        0x56 => 0x4E, // Keypad -
        0x57 => 0x45, // Keypad +
        0x58 => 0x4C, // Keypad Enter
        0x59 => 0x53, // Keypad 1
        0x5A => 0x54, // Keypad 2
        0x5B => 0x55, // Keypad 3
        0x5C => 0x56, // Keypad 4
        0x5D => 0x57, // Keypad 5
        0x5E => 0x58, // Keypad 6
        0x5F => 0x59, // Keypad 7
        0x60 => 0x5B, // Keypad 8
        0x61 => 0x5C, // Keypad 9
        0x62 => 0x52, // Keypad 0
        0x63 => 0x41, // Keypad .
        0x67 => 0x51, // Keypad =

        0x64 => 0x0A, // Non-US backslash

        0xE0 => 0x3B, // Control
        0xE1 => 0x38, // Shift
        0xE2 => 0x3A, // Option
        0xE3 => 0x37, // Command
        0xE4 => 0x3E, // Right Control
        0xE5 => 0x3C, // Right Shift
        0xE6 => 0x3D, // Right Option
        0xE7 => 0x36, // Right Command

        _ => return None,
    };
    Some(vk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use skm_core::keycode::key;

    #[test]
    fn every_mapped_key_round_trips() {
        let mut checked = 0;
        for vk in 0x00u16..=0x7E {
            let Some(code) = keycode_to_hid(vk) else {
                continue;
            };
            assert_eq!(
                hid_to_keycode(code),
                Some(vk),
                "virtual key {vk:#04x} did not round trip"
            );
            checked += 1;
        }
        assert!(checked > 100, "expected a full keyboard, only checked {checked}");
    }

    #[test]
    fn command_maps_to_the_gui_usage() {
        // Command must land on the HID GUI usage, the position the Windows key holds.
        // Getting this wrong would break every copy and paste shortcut across platforms.
        assert_eq!(keycode_to_hid(0x37), Some(key::LEFT_META));
        assert_eq!(keycode_to_hid(0x36), Some(key::RIGHT_META));
        assert_eq!(hid_to_keycode(key::LEFT_META), Some(0x37));
    }

    #[test]
    fn control_and_option_are_distinct_from_command() {
        assert_eq!(keycode_to_hid(0x3B), Some(key::LEFT_CTRL));
        assert_eq!(keycode_to_hid(0x3A), Some(key::LEFT_ALT));
        assert_ne!(keycode_to_hid(0x3B), keycode_to_hid(0x37));
    }

    #[test]
    fn letters_land_on_the_right_usages() {
        // Apple numbers A as 0x00 and C as 0x08; a transcription slip here would type
        // the wrong character on every keystroke.
        assert_eq!(keycode_to_hid(0x00), Some(key::A));
        assert_eq!(keycode_to_hid(0x08), Some(key::C));
        assert_eq!(keycode_to_hid(0x09), Some(key::V));
    }

    #[test]
    fn digits_are_not_in_numeric_order_on_the_wire() {
        // 5 is 0x17 and 6 is 0x16 - deliberately out of sequence in Apple's numbering.
        assert_eq!(keycode_to_hid(0x17), Some(KeyCode::new(0x22)));
        assert_eq!(keycode_to_hid(0x16), Some(KeyCode::new(0x23)));
    }

    #[test]
    fn arrows_map_to_their_hid_positions() {
        assert_eq!(keycode_to_hid(0x7E), Some(key::UP));
        assert_eq!(keycode_to_hid(0x7D), Some(key::DOWN));
        assert_eq!(keycode_to_hid(0x7B), Some(key::LEFT));
        assert_eq!(keycode_to_hid(0x7C), Some(key::RIGHT));
    }

    #[test]
    fn unmapped_codes_are_reported_rather_than_guessed() {
        assert_eq!(keycode_to_hid(0xFFF), None);
        assert_eq!(hid_to_keycode(KeyCode::new(0xFFF)), None);
    }
}
