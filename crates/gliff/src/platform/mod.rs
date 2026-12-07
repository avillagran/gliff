//! Native keyboard input translated to the Linux evdev codes on the wire.

mod linux;
mod macos;
mod windows;

use gtk4::gdk::Key;

#[cfg(target_os = "linux")]
pub use linux::ShortcutInhibitor;
#[cfg(target_os = "macos")]
pub use macos::{macos_keycode_to_evdev, ShortcutInhibitor};
#[cfg(windows)]
pub use windows::ShortcutInhibitor;

/// On Win32, read the original message time before forwarding the GTK key.
#[cfg(windows)]
pub fn current_key_event_time() -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetMessageTime;

    // SAFETY: GetMessageTime returns the Win32 timestamp of the last message retrieved on the calling UI thread.
    let time = unsafe { GetMessageTime() as u32 };
    Some(time)
}

#[cfg(not(windows))]
pub fn current_key_event_time() -> Option<u32> {
    None
}

pub fn keycode_to_evdev(keycode: u32, keyval: Key) -> Option<u32> {
    #[cfg(target_os = "linux")]
    let code = {
        let _ = keyval;
        linux::linux_keycode_to_evdev(keycode)
    };
    #[cfg(windows)]
    let code = windows::windows_vk_to_evdev(keycode, keyval);
    #[cfg(target_os = "macos")]
    let code = macos::macos_keycode_to_evdev(keycode, keyval);
    code
}

// Linux input-event-codes.h, in the order of the corresponding keys.
const LETTERS: [u32; 26] = [
    30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45,
    21, 44,
];
const DIGITS: [u32; 10] = [11, 2, 3, 4, 5, 6, 7, 8, 9, 10];
const KEYPAD_DIGITS: [u32; 10] = [82, 79, 80, 81, 75, 76, 77, 71, 72, 73];
const FUNCTION_KEYS: [u32; 24] = [
    59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88, 183, 184, 185, 186, 187, 188, 189, 190, 191,
    192, 193, 194,
];
pub const KEY_LEFTMETA: u32 = 125;
pub const KEY_RIGHTMETA: u32 = 126;

/// Fallback for keys the native backend does not identify. The server uses a
/// US keymap when the client cannot send one.
#[cfg_attr(all(target_os = "linux", not(test)), allow(dead_code))]
fn gdk_key_to_evdev(key: Key) -> Option<u32> {
    if (Key::F1..=Key::F24).contains(&key) {
        use gtk4::glib::translate::IntoGlib;
        return Some(FUNCTION_KEYS[(key.into_glib() - Key::F1.into_glib()) as usize]);
    }
    if let Some(code) = keypad_key_to_evdev(key) {
        return Some(code);
    }

    Some(match key {
        Key::Escape => 1,
        Key::BackSpace => 14,
        Key::Tab | Key::ISO_Left_Tab => 15,
        Key::Return => 28,
        Key::Control_L => 29,
        Key::Shift_L => 42,
        Key::Shift_R => 54,
        Key::Alt_L => 56,
        Key::Caps_Lock => 58,
        Key::Num_Lock => 69,
        Key::Scroll_Lock => 70,
        Key::Control_R => 97,
        Key::Print | Key::Sys_Req => 99,
        Key::Alt_R | Key::ISO_Level3_Shift => 100,
        Key::Home => 102,
        Key::Up => 103,
        Key::Page_Up => 104,
        Key::Left => 105,
        Key::Right => 106,
        Key::End => 107,
        Key::Down => 108,
        Key::Page_Down => 109,
        Key::Insert => 110,
        Key::Delete => 111,
        Key::AudioMute => 113,
        Key::AudioLowerVolume => 114,
        Key::AudioRaiseVolume => 115,
        Key::PowerOff => 116,
        Key::Pause => 119,
        Key::Hangul => 122,
        Key::Hangul_Hanja => 123,
        Key::Super_L | Key::Meta_L => KEY_LEFTMETA,
        Key::Super_R | Key::Meta_R => KEY_RIGHTMETA,
        Key::Menu | Key::Multi_key => 127,
        Key::Stop => 128,
        Key::Help => 138,
        Key::Sleep => 142,
        Key::WakeUp => 143,
        Key::Mail => 155,
        Key::Back => 158,
        Key::Forward => 159,
        Key::Eject => 161,
        Key::AudioNext => 163,
        Key::AudioPlay => 164,
        Key::AudioPrev => 165,
        Key::AudioStop => 166,
        Key::AudioRecord => 167,
        Key::AudioRewind => 168,
        Key::HomePage => 172,
        Key::Refresh => 173,
        Key::AudioPause => 201,
        Key::Search => 217,
        Key::AudioForward => 208,
        Key::MonBrightnessDown => 224,
        Key::MonBrightnessUp => 225,
        Key::AudioMedia => 226,
        Key::KbdBrightnessDown => 229,
        Key::KbdBrightnessUp => 230,
        Key::Favorites => 0x16c,
        Key::Zenkaku_Hankaku => 85,
        Key::Henkan => 92,
        Key::Hiragana_Katakana => 93,
        Key::Muhenkan | Key::Eisu_toggle => 94,
        _ => match key.to_unicode()?.to_ascii_lowercase() {
            c @ 'a'..='z' => LETTERS[(c as u32 - u32::from(b'a')) as usize],
            c @ '0'..='9' => DIGITS[(c as u32 - u32::from(b'0')) as usize],
            '!' => 2,
            '@' => 3,
            '#' => 4,
            '$' => 5,
            '%' => 6,
            '^' => 7,
            '&' => 8,
            '*' => 9,
            '(' => 10,
            ')' => 11,
            '-' | '_' => 12,
            '=' | '+' => 13,
            '[' | '{' => 26,
            ']' | '}' => 27,
            ';' | ':' => 39,
            '\'' | '"' => 40,
            '`' | '~' => 41,
            '\\' | '|' => 43,
            ',' | '<' => 51,
            '.' | '>' => 52,
            '/' | '?' => 53,
            ' ' => 57,
            '¥' => 124,
            _ => return None,
        },
    })
}

fn keypad_key_to_evdev(key: Key) -> Option<u32> {
    Some(match key {
        Key::KP_0 | Key::KP_Insert => KEYPAD_DIGITS[0],
        Key::KP_1 | Key::KP_End => KEYPAD_DIGITS[1],
        Key::KP_2 | Key::KP_Down => KEYPAD_DIGITS[2],
        Key::KP_3 | Key::KP_Page_Down => KEYPAD_DIGITS[3],
        Key::KP_4 | Key::KP_Left => KEYPAD_DIGITS[4],
        Key::KP_5 | Key::KP_Begin => KEYPAD_DIGITS[5],
        Key::KP_6 | Key::KP_Right => KEYPAD_DIGITS[6],
        Key::KP_7 | Key::KP_Home => KEYPAD_DIGITS[7],
        Key::KP_8 | Key::KP_Up => KEYPAD_DIGITS[8],
        Key::KP_9 | Key::KP_Page_Up => KEYPAD_DIGITS[9],
        Key::KP_Multiply => 55,
        Key::KP_Subtract => 74,
        Key::KP_Add => 78,
        Key::KP_Decimal | Key::KP_Delete => 83,
        Key::KP_Enter => 96,
        Key::KP_Divide => 98,
        Key::KP_Equal => 117,
        Key::KP_Separator => 121,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdk_fallback_covers_text_navigation_keypad_and_media() {
        for (key, expected) in [
            (Key::a, 30),
            (Key::Z, 44),
            (Key::_0, 11),
            (Key::exclam, 2),
            (Key::question, 53),
            (Key::ISO_Left_Tab, 15),
            (Key::ISO_Level3_Shift, 100),
            (Key::Meta_L, 125),
            (Key::Super_R, 126),
            (Key::Menu, 127),
            (Key::Page_Up, 104),
            (Key::F10, 68),
            (Key::F13, 183),
            (Key::F24, 194),
            (Key::KP_Page_Up, 73),
            (Key::KP_Enter, 96),
            (Key::KP_Divide, 98),
            (Key::AudioMute, 113),
            (Key::AudioNext, 163),
        ] {
            assert_eq!(gdk_key_to_evdev(key), Some(expected), "{key:?}");
        }
        assert_eq!(gdk_key_to_evdev(Key::VoidSymbol), None);
    }
}
