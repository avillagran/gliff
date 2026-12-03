use gtk4::gdk::Key;
#[cfg(target_os = "macos")]
use libadwaita as adw;

use super::{gdk_key_to_evdev, KEY_LEFTMETA, KEY_RIGHTMETA};

/// Cocoa keyboard events carry Carbon virtual key codes.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(super) fn macos_keycode_to_evdev(keycode: u32, key: Key) -> Option<u32> {
    Some(match keycode {
        0x00 => 30,            // A
        0x01 => 31,            // S
        0x02 => 32,            // D
        0x03 => 33,            // F
        0x04 => 35,            // H
        0x05 => 34,            // G
        0x06 => 44,            // Z
        0x07 => 45,            // X
        0x08 => 46,            // C
        0x09 => 47,            // V
        0x0a => 86,            // ISO Section
        0x0b => 48,            // B
        0x0c => 16,            // Q
        0x0d => 17,            // W
        0x0e => 18,            // E
        0x0f => 19,            // R
        0x10 => 21,            // Y
        0x11 => 20,            // T
        0x12 => 2,             // 1
        0x13 => 3,             // 2
        0x14 => 4,             // 3
        0x15 => 5,             // 4
        0x16 => 7,             // 6
        0x17 => 6,             // 5
        0x18 => 13,            // Equal
        0x19 => 10,            // 9
        0x1a => 8,             // 7
        0x1b => 12,            // Minus
        0x1c => 9,             // 8
        0x1d => 11,            // 0
        0x1e => 27,            // Right Bracket
        0x1f => 24,            // O
        0x20 => 22,            // U
        0x21 => 26,            // Left Bracket
        0x22 => 23,            // I
        0x23 => 25,            // P
        0x24 => 28,            // Return
        0x25 => 38,            // L
        0x26 => 36,            // J
        0x27 => 40,            // Quote
        0x28 => 37,            // K
        0x29 => 39,            // Semicolon
        0x2a => 43,            // Backslash
        0x2b => 51,            // Comma
        0x2c => 53,            // Slash
        0x2d => 49,            // N
        0x2e => 50,            // M
        0x2f => 52,            // Period
        0x30 => 15,            // Tab
        0x31 => 57,            // Space
        0x32 => 41,            // Grave
        0x33 => 14,            // Delete (backspace)
        0x35 => 1,             // Escape
        0x36 => KEY_RIGHTMETA, // Right Command
        0x37 => KEY_LEFTMETA,  // Command
        0x38 => 42,            // Shift
        0x39 => 58,            // Caps Lock
        0x3a => 56,            // Option
        0x3b => 29,            // Control
        0x3c => 54,            // Right Shift
        0x3d => 100,           // Right Option
        0x3e => 97,            // Right Control
        0x3f => 0x1d0,         // Function
        0x40 => 187,           // F17
        0x41 => 83,            // Keypad Decimal
        0x43 => 55,            // Keypad Multiply
        0x45 => 78,            // Keypad Plus
        0x47 => 69,            // Keypad Clear
        0x48 => 115,           // Volume Up
        0x49 => 114,           // Volume Down
        0x4a => 113,           // Mute
        0x4b => 98,            // Keypad Divide
        0x4c => 96,            // Keypad Enter
        0x4e => 74,            // Keypad Minus
        0x4f => 188,           // F18
        0x50 => 189,           // F19
        0x51 => 117,           // Keypad Equals
        0x52 => 82,            // Keypad 0
        0x53 => 79,            // Keypad 1
        0x54 => 80,            // Keypad 2
        0x55 => 81,            // Keypad 3
        0x56 => 75,            // Keypad 4
        0x57 => 76,            // Keypad 5
        0x58 => 77,            // Keypad 6
        0x59 => 71,            // Keypad 7
        0x5a => 190,           // F20
        0x5b => 72,            // Keypad 8
        0x5c => 73,            // Keypad 9
        0x5d => 124,           // JIS Yen
        0x5e => 89,            // JIS Underscore (Ro)
        0x5f => 95,            // JIS Keypad Comma
        0x60 => 63,            // F5
        0x61 => 64,            // F6
        0x62 => 65,            // F7
        0x63 => 61,            // F3
        0x64 => 66,            // F8
        0x65 => 67,            // F9
        0x66 => 94,            // JIS Eisu
        0x67 => 87,            // F11
        0x68 => 93,            // JIS Kana
        0x69 => 183,           // F13
        0x6a => 186,           // F16
        0x6b => 184,           // F14
        0x6d => 68,            // F10
        0x6f => 88,            // F12
        0x71 => 185,           // F15
        0x72 => 138,           // Help
        0x73 => 102,           // Home
        0x74 => 104,           // Page Up
        0x75 => 111,           // Forward Delete
        0x76 => 62,            // F4
        0x77 => 107,           // End
        0x78 => 60,            // F2
        0x79 => 109,           // Page Down
        0x7a => 59,            // F1
        0x7b => 105,           // Left Arrow
        0x7c => 106,           // Right Arrow
        0x7d => 108,           // Down Arrow
        0x7e => 103,           // Up Arrow
        _ => return gdk_key_to_evdev(key),
    })
}

#[cfg(target_os = "macos")]
pub struct ShortcutInhibitor;

#[cfg(target_os = "macos")]
impl ShortcutInhibitor {
    pub fn new(
        _window: &adw::ApplicationWindow,
        _send: impl Fn(u32, bool, Option<u32>) + 'static,
    ) -> Self {
        Self
    }

    pub fn inhibit(&self, _window: &adw::ApplicationWindow) {
        tracing::debug!("macOS system shortcuts remain local");
    }

    pub fn restore(&self, _window: &adw::ApplicationWindow) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carbon_ansi_iso_and_jis_keys() {
        for (native, code) in [
            (0x00, 30),
            (0x09, 47),
            (0x0a, 86),
            (0x12, 2),
            (0x1d, 11),
            (0x2c, 53),
            (0x33, 14),
            (0x5d, 124),
            (0x5e, 89),
            (0x5f, 95),
            (0x66, 94),
            (0x68, 93),
        ] {
            assert_eq!(
                macos_keycode_to_evdev(native, Key::VoidSymbol),
                Some(code),
                "{native:#x}"
            );
        }
        assert_eq!(macos_keycode_to_evdev(0x00, Key::Q), Some(30));
    }

    #[test]
    fn carbon_modifiers_keep_their_side() {
        for (native, code) in [
            (0x36, 126),
            (0x37, 125),
            (0x38, 42),
            (0x39, 58),
            (0x3a, 56),
            (0x3b, 29),
            (0x3c, 54),
            (0x3d, 100),
            (0x3e, 97),
        ] {
            assert_eq!(
                macos_keycode_to_evdev(native, Key::VoidSymbol),
                Some(code),
                "{native:#x}"
            );
        }
    }

    #[test]
    fn carbon_keypad_navigation_and_function_keys() {
        for (native, code) in [
            (0x41, 83),
            (0x4b, 98),
            (0x4c, 96),
            (0x52, 82),
            (0x5c, 73),
            (0x73, 102),
            (0x74, 104),
            (0x75, 111),
            (0x7b, 105),
            (0x7c, 106),
            (0x7d, 108),
            (0x7e, 103),
        ] {
            assert_eq!(
                macos_keycode_to_evdev(native, Key::VoidSymbol),
                Some(code),
                "{native:#x}"
            );
        }
        let function_codes = [
            0x7a, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6d, 0x67, 0x6f, 0x69, 0x6b,
            0x71, 0x6a, 0x40, 0x4f, 0x50, 0x5a,
        ];
        for (native, code) in function_codes.into_iter().zip(super::super::FUNCTION_KEYS) {
            assert_eq!(
                macos_keycode_to_evdev(native, Key::VoidSymbol),
                Some(code),
                "{native:#x}"
            );
        }
        assert_eq!(macos_keycode_to_evdev(0xff, Key::AudioMute), Some(113));
        assert_eq!(macos_keycode_to_evdev(0xff, Key::VoidSymbol), None);
    }
}
