#[cfg(windows)]
mod shortcuts;
#[cfg(windows)]
pub use shortcuts::ShortcutInhibitor;

use gtk4::gdk::Key;

use super::{
    gdk_key_to_evdev, keypad_key_to_evdev, DIGITS, FUNCTION_KEYS, KEYPAD_DIGITS, KEY_LEFTMETA,
    KEY_RIGHTMETA, LETTERS,
};

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyRoute {
    Up,
    Local,
    Remote,
}

#[cfg(any(windows, test))]
impl KeyRoute {
    /// A physical press keeps its route until keyup, including auto-repeat.
    fn transition(self, pressed: bool, captured: bool) -> (Self, bool) {
        match (pressed, self) {
            (true, Self::Up) if captured => (Self::Remote, true),
            (true, Self::Up | Self::Local) => (Self::Local, false),
            (true, Self::Remote) => (Self::Remote, true),
            (false, route) => (Self::Up, route == Self::Remote),
        }
    }
}

/// GDK Win32 reports virtual-key codes. Use the keyval for keys where GDK
/// can distinguish a side or the numeric keypad. Num Lock off can produce
/// ordinary navigation VKeys and keyvals, which map to navigation codes.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(super) fn windows_vk_to_evdev(vk: u32, key: Key) -> Option<u32> {
    if let Some(code) = keypad_key_to_evdev(key) {
        return Some(code);
    }

    Some(match vk {
        0x08 => 14, // VK_BACK
        0x09 => 15, // VK_TAB
        0x0c => 76, // VK_CLEAR (keypad 5 with Num Lock off)
        0x0d => 28, // VK_RETURN
        0x10 if key == Key::Shift_R => 54,
        0x10 | 0xa0 => 42, // VK_SHIFT, VK_LSHIFT
        0x11 if key == Key::Control_R => 97,
        0x11 | 0xa2 => 29, // VK_CONTROL, VK_LCONTROL
        0x12 if matches!(key, Key::Alt_R | Key::ISO_Level3_Shift) => 100,
        0x12 | 0xa4 => 56, // VK_MENU, VK_LMENU
        0x13 => 119,       // VK_PAUSE
        0x14 => 58,        // VK_CAPITAL
        0x15 if key == Key::Hangul => 122,
        0x15 => 93, // VK_KANA
        0x19 if key == Key::Hangul_Hanja => 123,
        0x19 => 85,        // VK_KANJI
        0x1b => 1,         // VK_ESCAPE
        0x1c => 92,        // VK_CONVERT
        0x1d => 94,        // VK_NONCONVERT
        0x20 => 57,        // VK_SPACE
        0x21 => 104,       // VK_PRIOR
        0x22 => 109,       // VK_NEXT
        0x23 => 107,       // VK_END
        0x24 => 102,       // VK_HOME
        0x25 => 105,       // VK_LEFT
        0x26 => 103,       // VK_UP
        0x27 => 106,       // VK_RIGHT
        0x28 => 108,       // VK_DOWN
        0x2a | 0x2c => 99, // VK_PRINT, VK_SNAPSHOT
        0x2d => 110,       // VK_INSERT
        0x2e => 111,       // VK_DELETE
        0x2f => 138,       // VK_HELP
        0x30..=0x39 => DIGITS[(vk - 0x30) as usize],
        0x41..=0x5a => LETTERS[(vk - 0x41) as usize],
        0x5b => KEY_LEFTMETA,  // VK_LWIN
        0x5c => KEY_RIGHTMETA, // VK_RWIN
        0x5d => 127,           // VK_APPS
        0x5f => 142,           // VK_SLEEP
        0x60..=0x69 => KEYPAD_DIGITS[(vk - 0x60) as usize],
        0x6a => 55,  // VK_MULTIPLY
        0x6b => 78,  // VK_ADD
        0x6c => 121, // VK_SEPARATOR
        0x6d => 74,  // VK_SUBTRACT
        0x6e => 83,  // VK_DECIMAL
        0x6f => 98,  // VK_DIVIDE
        0x70..=0x87 => FUNCTION_KEYS[(vk - 0x70) as usize],
        0x90 => 69,    // VK_NUMLOCK
        0x91 => 70,    // VK_SCROLL
        0x92 => 117,   // VK_OEM_NEC_EQUAL
        0xa1 => 54,    // VK_RSHIFT
        0xa3 => 97,    // VK_RCONTROL
        0xa5 => 100,   // VK_RMENU
        0xa6 => 158,   // VK_BROWSER_BACK
        0xa7 => 159,   // VK_BROWSER_FORWARD
        0xa8 => 173,   // VK_BROWSER_REFRESH
        0xa9 => 128,   // VK_BROWSER_STOP
        0xaa => 217,   // VK_BROWSER_SEARCH
        0xab => 0x16c, // VK_BROWSER_FAVORITES
        0xac => 172,   // VK_BROWSER_HOME
        0xad => 113,   // VK_VOLUME_MUTE
        0xae => 114,   // VK_VOLUME_DOWN
        0xaf => 115,   // VK_VOLUME_UP
        0xb0 => 163,   // VK_MEDIA_NEXT_TRACK
        0xb1 => 165,   // VK_MEDIA_PREV_TRACK
        0xb2 => 166,   // VK_MEDIA_STOP
        0xb3 => 164,   // VK_MEDIA_PLAY_PAUSE
        0xb4 => 155,   // VK_LAUNCH_MAIL
        0xb5 => 226,   // VK_LAUNCH_MEDIA_SELECT
        0xb6 => 157,   // VK_LAUNCH_APP1 (KEY_COMPUTER)
        0xb7 => 140,   // VK_LAUNCH_APP2 (KEY_CALC)
        0xba => 39,    // VK_OEM_1 (;)
        0xbb => 13,    // VK_OEM_PLUS (=)
        0xbc => 51,    // VK_OEM_COMMA
        0xbd => 12,    // VK_OEM_MINUS
        0xbe => 52,    // VK_OEM_PERIOD
        0xbf => 53,    // VK_OEM_2 (/)
        0xc0 => 41,    // VK_OEM_3 (grave)
        0xdb => 26,    // VK_OEM_4 ([)
        0xdc => 43,    // VK_OEM_5 (backslash)
        0xdd => 27,    // VK_OEM_6 (])
        0xde => 40,    // VK_OEM_7 (apostrophe)
        0xe2 => 86,    // VK_OEM_102 (ISO extra key)
        _ => return gdk_key_to_evdev(key),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_logo_repeat_after_focus_enters_gliff_stays_local() {
        let (route, swallowed) = KeyRoute::Up.transition(true, false);
        assert_eq!((route, swallowed), (KeyRoute::Local, false));
        let (route, swallowed) = route.transition(true, true);
        assert_eq!((route, swallowed), (KeyRoute::Local, false));
        assert_eq!(route.transition(false, false), (KeyRoute::Up, false));
    }

    #[test]
    fn captured_logo_release_after_focus_leaves_gliff_stays_swallowed() {
        let (route, swallowed) = KeyRoute::Up.transition(true, true);
        assert_eq!((route, swallowed), (KeyRoute::Remote, true));
        assert_eq!(route.transition(true, false), (KeyRoute::Remote, true));
        assert_eq!(route.transition(false, false), (KeyRoute::Up, true));
    }

    #[test]
    fn win32_letters_digits_and_function_keys() {
        for (base, expected) in [
            (0x41, LETTERS.as_slice()),
            (0x30, DIGITS.as_slice()),
            (0x70, FUNCTION_KEYS.as_slice()),
        ] {
            for (offset, &code) in expected.iter().enumerate() {
                assert_eq!(
                    windows_vk_to_evdev(base + offset as u32, Key::VoidSymbol),
                    Some(code)
                );
            }
        }
        // The keyval can be shifted or in another layout.
        assert_eq!(windows_vk_to_evdev(0x41, Key::Q), Some(30));
    }

    #[test]
    fn win32_modifiers_keep_their_side() {
        for (vk, key, code) in [
            (0x10, Key::Shift_L, 42),
            (0x10, Key::Shift_R, 54),
            (0xa1, Key::Shift_R, 54),
            (0x11, Key::Control_L, 29),
            (0x11, Key::Control_R, 97),
            (0xa3, Key::Control_R, 97),
            (0x12, Key::Alt_L, 56),
            (0x12, Key::Alt_R, 100),
            (0x12, Key::ISO_Level3_Shift, 100),
            (0xa5, Key::Alt_R, 100),
            (0x5b, Key::Meta_L, 125),
            (0x5c, Key::Meta_R, 126),
            (0x5d, Key::Menu, 127),
        ] {
            assert_eq!(windows_vk_to_evdev(vk, key), Some(code), "{vk:#x} {key:?}");
        }
    }

    #[test]
    fn win32_keypad_virtual_keys_and_return() {
        for (vk, key, code) in [
            (0x60, Key::KP_0, 82),
            (0x61, Key::KP_1, 79),
            (0x62, Key::KP_2, 80),
            (0x63, Key::KP_3, 81),
            (0x64, Key::KP_4, 75),
            (0x65, Key::KP_5, 76),
            (0x66, Key::KP_6, 77),
            (0x67, Key::KP_7, 71),
            (0x68, Key::KP_8, 72),
            (0x69, Key::KP_9, 73),
            (0x6f, Key::KP_Divide, 98),
        ] {
            assert_eq!(windows_vk_to_evdev(vk, key), Some(code), "{vk:#x} {key:?}");
            assert_eq!(windows_vk_to_evdev(vk, Key::VoidSymbol), Some(code));
        }
        assert_eq!(windows_vk_to_evdev(0x0d, Key::Return), Some(28));
        // Preserve the keypad distinction whenever GDK supplies it.
        assert_eq!(windows_vk_to_evdev(0x0d, Key::KP_Enter), Some(96));
    }

    #[test]
    fn win32_oem_navigation_and_media() {
        for (vk, key, code) in [
            (0xba, Key::colon, 39),
            (0xdc, Key::bar, 43),
            (0xe2, Key::less, 86),
            (0x2d, Key::Insert, 110),
            (0x2e, Key::Delete, 111),
            (0x0c, Key::Clear, 76),
            (0xbf, Key::slash, 53),
            (0x25, Key::Left, 105),
            (0xae, Key::VoidSymbol, 114),
            (0xb3, Key::VoidSymbol, 164),
            (0, Key::F24, 194),
        ] {
            assert_eq!(windows_vk_to_evdev(vk, key), Some(code), "{vk:#x} {key:?}");
        }
        assert_eq!(windows_vk_to_evdev(0, Key::VoidSymbol), None);
    }
}
