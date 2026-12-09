//! Build a self-contained XKB format v1 keymap string from a 4-level
//! `(codepoint, is_dead)` table indexed by Linux evdev keycode.
//!
//! On macOS, `keymap.rs` populates this table from Carbon's active
//! `UCKeyboardLayout` (`TISCopyCurrentKeyboardLayoutInputSource` +
//! `UCKeyTranslate`), so the remote Linux `gliff-server` (Wayland virtual
//! keyboard) mirrors the Mac's exact keyboard layout (e.g. `latam`, `es`,
//! `de`, `fr`, `br`, `us`, custom layouts) without requiring any server-side
//! configuration.

use std::fmt::Write;

/// One physical key's 4 XKB shift levels: `[base, Shift, AltGr, Shift+AltGr]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyLevels {
    pub evdev: u32,
    pub cp: [u32; 4],
    pub dead: [bool; 4],
}

/// Physical Carbon virtual keycodes that produce printable characters (plus
/// space/ISO keys) paired with their Linux evdev codes from
/// `platform::macos::macos_keycode_to_evdev`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const MACOS_PRINTABLE_KEYS: &[(u16, u32)] = &[
    (0x00, 30), // A
    (0x01, 31), // S
    (0x02, 32), // D
    (0x03, 33), // F
    (0x04, 35), // H
    (0x05, 34), // G
    (0x06, 44), // Z
    (0x07, 45), // X
    (0x08, 46), // C
    (0x09, 47), // V
    (0x0a, 86), // ISO Section (<LSGT>)
    (0x0b, 48), // B
    (0x0c, 16), // Q
    (0x0d, 17), // W
    (0x0e, 18), // E
    (0x0f, 19), // R
    (0x10, 21), // Y
    (0x11, 20), // T
    (0x12, 2),  // 1
    (0x13, 3),  // 2
    (0x14, 4),  // 3
    (0x15, 5),  // 4
    (0x16, 7),  // 6
    (0x17, 6),  // 5
    (0x18, 13), // Equal
    (0x19, 10), // 9
    (0x1a, 8),  // 7
    (0x1b, 12), // Minus
    (0x1c, 9),  // 8
    (0x1d, 11), // 0
    (0x1e, 27), // Right Bracket
    (0x1f, 24), // O
    (0x20, 22), // U
    (0x21, 26), // Left Bracket
    (0x22, 23), // I
    (0x23, 25), // P
    (0x25, 38), // L
    (0x26, 36), // J
    (0x27, 40), // Quote
    (0x28, 37), // K
    (0x29, 39), // Semicolon
    (0x2a, 43), // Backslash
    (0x2b, 51), // Comma
    (0x2c, 53), // Slash
    (0x2d, 49), // N
    (0x2e, 50), // M
    (0x2f, 52), // Period
    (0x32, 41), // Grave (<TLDE>)
];

fn xkb_key_name(evdev: u32) -> String {
    format!("K{evdev:03}")
}

fn dead_keysym_for(cp: u32) -> &'static str {
    match cp {
        0x00B4 | 0x0027 | 0x02CA | 0x0301 => "dead_acute",
        0x0060 | 0x02CB | 0x0300 => "dead_grave",
        0x005E | 0x02C6 | 0x0302 => "dead_circumflex",
        0x007E | 0x02DC | 0x0303 => "dead_tilde",
        0x00A8 | 0x0022 | 0x0308 => "dead_diaeresis",
        0x00B8 | 0x0327 => "dead_cedilla",
        0x02DA | 0x00B0 | 0x030A => "dead_abovering",
        0x00AF | 0x02C9 | 0x0304 => "dead_macron",
        0x02D8 | 0x0306 => "dead_breve",
        0x02D9 | 0x0307 => "dead_abovedot",
        0x02DD | 0x030B => "dead_doubleacute",
        0x02C7 | 0x030C => "dead_caron",
        0x02DB | 0x0328 => "dead_ogonek",
        _ => "NoSymbol",
    }
}

fn keysym_for(cp: u32, is_dead: bool) -> String {
    if is_dead {
        return dead_keysym_for(cp).to_owned();
    }
    if cp == 0 || cp < 0x20 || cp == 0x7F {
        return "NoSymbol".to_owned();
    }
    if cp == 0x20 {
        return "space".to_owned();
    }
    // Use plain ASCII letters/digits directly for readability, and `UXXXX`
    // Unicode keysyms for everything else (supported natively by libxkbcommon).
    if let Some(ch) = char::from_u32(cp) {
        if ch.is_ascii_alphanumeric() {
            return ch.to_string();
        }
    }
    if cp <= 0xFFFF {
        format!("U{cp:04X}")
    } else {
        format!("U{cp:06X}")
    }
}

fn is_alphabetic_pair(base: u32, shifted: u32, base_dead: bool, shift_dead: bool) -> bool {
    if base_dead || shift_dead {
        return false;
    }
    match (char::from_u32(base), char::from_u32(shifted)) {
        (Some(a), Some(b)) => a.is_lowercase() && b.is_uppercase(),
        _ => false,
    }
}

/// Fixed non-printable / control / navigation / modifier / keypad keys
/// (`(evdev_code, xkb_key_name, symbol_expression)`).
const FIXED_KEYS: &[(u32, &str, &str)] = &[
    (1, "ESC", "[ Escape ]"),
    (14, "BKSP", "[ BackSpace ]"),
    (15, "TAB", "[ Tab, ISO_Left_Tab ]"),
    (28, "RTRN", "[ Return ]"),
    (29, "LCTL", "[ Control_L ]"),
    (42, "LFSH", "[ Shift_L ]"),
    (54, "RTSH", "[ Shift_R ]"),
    (55, "KPMU", "[ KP_Multiply ]"),
    (56, "LALT", "[ Alt_L ]"),
    (57, "SPCE", "[ space ]"),
    (58, "CAPS", "[ Caps_Lock ]"),
    (59, "FK01", "[ F1 ]"),
    (60, "FK02", "[ F2 ]"),
    (61, "FK03", "[ F3 ]"),
    (62, "FK04", "[ F4 ]"),
    (63, "FK05", "[ F5 ]"),
    (64, "FK06", "[ F6 ]"),
    (65, "FK07", "[ F7 ]"),
    (66, "FK08", "[ F8 ]"),
    (67, "FK09", "[ F9 ]"),
    (68, "FK10", "[ F10 ]"),
    (69, "NMLK", "[ Num_Lock ]"),
    (71, "KP7", "[ KP_Home, KP_7 ]"),
    (72, "KP8", "[ KP_Up, KP_8 ]"),
    (73, "KP9", "[ KP_Prior, KP_9 ]"),
    (74, "KPSU", "[ KP_Subtract ]"),
    (75, "KP4", "[ KP_Left, KP_4 ]"),
    (76, "KP5", "[ KP_Begin, KP_5 ]"),
    (77, "KP6", "[ KP_Right, KP_6 ]"),
    (78, "KPAD", "[ KP_Add ]"),
    (79, "KP1", "[ KP_End, KP_1 ]"),
    (80, "KP2", "[ KP_Down, KP_2 ]"),
    (81, "KP3", "[ KP_Next, KP_3 ]"),
    (82, "KP0", "[ KP_Insert, KP_0 ]"),
    (83, "KPDL", "[ KP_Delete, KP_Decimal ]"),
    (87, "FK11", "[ F11 ]"),
    (88, "FK12", "[ F12 ]"),
    (96, "KPEN", "[ KP_Enter ]"),
    (97, "RCTL", "[ Control_R ]"),
    (98, "KPDV", "[ KP_Divide ]"),
    (100, "RALT", "[ ISO_Level3_Shift ]"),
    (102, "HOME", "[ Home ]"),
    (103, "UP", "[ Up ]"),
    (104, "PGUP", "[ Prior ]"),
    (105, "LEFT", "[ Left ]"),
    (106, "RGHT", "[ Right ]"),
    (107, "END", "[ End ]"),
    (108, "DOWN", "[ Down ]"),
    (109, "PGDN", "[ Next ]"),
    (110, "INS", "[ Insert ]"),
    (111, "DELE", "[ Delete ]"),
    (113, "MUTE", "[ XF86AudioMute ]"),
    (114, "VOL-", "[ XF86AudioLowerVolume ]"),
    (115, "VOL+", "[ XF86AudioRaiseVolume ]"),
    (117, "KPEQ", "[ KP_Equal ]"),
    (125, "LWIN", "[ Super_L ]"),
    (126, "RWIN", "[ Super_R ]"),
    (183, "FK13", "[ F13 ]"),
    (184, "FK14", "[ F14 ]"),
    (185, "FK15", "[ F15 ]"),
    (186, "FK16", "[ F16 ]"),
    (187, "FK17", "[ F17 ]"),
    (188, "FK18", "[ F18 ]"),
    (189, "FK19", "[ F19 ]"),
    (190, "FK20", "[ F20 ]"),
];

/// Compile a full XKB v1 keymap text from `keys`.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn build_xkb_keymap(keys: &[KeyLevels]) -> String {
    let mut out = String::with_capacity(8192);
    out.push_str("xkb_keymap {\n");

    // 1. Keycodes (XKB keycode = evdev + 8)
    out.push_str("xkb_keycodes \"gliff_macos\" {\n");
    out.push_str("\tminimum = 8;\n\tmaximum = 255;\n");
    for &(evdev, name, _) in FIXED_KEYS {
        let _ = writeln!(out, "\t<{name}> = {};", evdev + 8);
    }
    for k in keys {
        let name = xkb_key_name(k.evdev);
        let _ = writeln!(out, "\t<{name}> = {};", k.evdev + 8);
    }
    out.push_str("};\n\n");

    // 2. Types
    out.push_str(
        r#"xkb_types "gliff_macos" {
	virtual_modifiers NumLock, Alt, LevelThree, Super;

	type "ONE_LEVEL" {
		modifiers = none;
		level_name[Level1] = "Any";
	};
	type "TWO_LEVEL" {
		modifiers = Shift;
		map[Shift] = Level2;
		level_name[Level1] = "Base";
		level_name[Level2] = "Shift";
	};
	type "KEYPAD" {
		modifiers = Shift+NumLock;
		map[Shift] = Level2;
		map[NumLock] = Level2;
		level_name[Level1] = "Base";
		level_name[Level2] = "Number";
	};
	type "FOUR_LEVEL" {
		modifiers = Shift+LevelThree;
		map[Shift] = Level2;
		map[LevelThree] = Level3;
		map[Shift+LevelThree] = Level4;
		level_name[Level1] = "Base";
		level_name[Level2] = "Shift";
		level_name[Level3] = "Alt Base";
		level_name[Level4] = "Shift Alt";
	};
	type "FOUR_LEVEL_ALPHABETIC" {
		modifiers = Shift+Lock+LevelThree;
		map[Shift] = Level2;
		map[Lock] = Level2;
		map[LevelThree] = Level3;
		map[Shift+LevelThree] = Level4;
		map[Lock+LevelThree] = Level4;
		map[Lock+Shift+LevelThree] = Level3;
		level_name[Level1] = "Base";
		level_name[Level2] = "Shift";
		level_name[Level3] = "Alt Base";
		level_name[Level4] = "Shift Alt";
	};
};

"#,
    );

    // 3. Compatibility
    out.push_str(
        r#"xkb_compatibility "gliff_macos" {
	virtual_modifiers NumLock, Alt, LevelThree, Super;

	interpret.useModMapMods = AnyLevel;
	interpret.repeat = False;

	interpret Shift_L+AnyOfOrNone(all) { action = SetMods(modifiers=Shift,clearLocks); };
	interpret Shift_R+AnyOfOrNone(all) { action = SetMods(modifiers=Shift,clearLocks); };
	interpret Control_L+AnyOfOrNone(all) { action = SetMods(modifiers=Control,clearLocks); };
	interpret Control_R+AnyOfOrNone(all) { action = SetMods(modifiers=Control,clearLocks); };
	interpret Caps_Lock+AnyOfOrNone(all) { action = LockMods(modifiers=Lock); };
	interpret Alt_L+AnyOfOrNone(all) {
		virtualModifier = Alt;
		action = SetMods(modifiers=modMapMods,clearLocks);
	};
	interpret Super_L+AnyOfOrNone(all) {
		virtualModifier = Super;
		action = SetMods(modifiers=modMapMods,clearLocks);
	};
	interpret Super_R+AnyOfOrNone(all) {
		virtualModifier = Super;
		action = SetMods(modifiers=modMapMods,clearLocks);
	};
	interpret Num_Lock+AnyOfOrNone(all) {
		virtualModifier = NumLock;
		action = LockMods(modifiers=modMapMods);
	};
	interpret ISO_Level3_Shift+AnyOfOrNone(all) {
		virtualModifier = LevelThree;
		useModMapMods = level1;
		action = SetMods(modifiers=LevelThree,clearLocks);
	};
	interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods,clearLocks); };
};

"#,
    );

    // 4. Symbols
    out.push_str("xkb_symbols \"gliff_macos\" {\n");
    out.push_str("\tname[group1] = \"macOS\";\n");
    for &(evdev, name, syms) in FIXED_KEYS {
        let key_type = match evdev {
            15 => Some("TWO_LEVEL"),
            71..=73 | 75..=77 | 79..=83 => Some("KEYPAD"),
            _ => Some("ONE_LEVEL"),
        };
        if let Some(t) = key_type {
            let _ = writeln!(
                out,
                "\tkey <{name}> {{ type = \"{t}\", symbols[Group1] = {syms} }};"
            );
        }
    }
    for k in keys {
        let name = xkb_key_name(k.evdev);
        let s0 = keysym_for(k.cp[0], k.dead[0]);
        let s1 = keysym_for(k.cp[1], k.dead[1]);
        let s2 = keysym_for(k.cp[2], k.dead[2]);
        let s3 = keysym_for(k.cp[3], k.dead[3]);
        if s0 == "NoSymbol" && s1 == "NoSymbol" && s2 == "NoSymbol" && s3 == "NoSymbol" {
            continue;
        }
        let key_type = if is_alphabetic_pair(k.cp[0], k.cp[1], k.dead[0], k.dead[1]) {
            "FOUR_LEVEL_ALPHABETIC"
        } else {
            "FOUR_LEVEL"
        };
        let _ = writeln!(
            out,
            "\tkey <{name}> {{ type = \"{key_type}\", symbols[Group1] = [ {s0}, {s1}, {s2}, {s3} ] }};"
        );
    }
    out.push_str(
        r#"	modifier_map Shift { <LFSH>, <RTSH> };
	modifier_map Lock { <CAPS> };
	modifier_map Control { <LCTL>, <RCTL> };
	modifier_map Mod1 { <LALT> };
	modifier_map Mod2 { <NMLK> };
	modifier_map Mod4 { <LWIN>, <RWIN> };
	modifier_map Mod5 { <RALT> };
};
};
"#,
    );
    out
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use xkbcommon::xkb;

    #[test]
    fn compiles_latam_layout_with_real_xkbcommon() {
        let keys = vec![
            // Q: q / Q / @ (Option+Q on macOS LATAM)
            KeyLevels {
                evdev: 16,
                cp: ['q' as u32, 'Q' as u32, '@' as u32, 0],
                dead: [false; 4],
            },
            // Semicolon key on LATAM: ñ / Ñ
            KeyLevels {
                evdev: 39,
                cp: ['ñ' as u32, 'Ñ' as u32, '~' as u32, 0],
                dead: [false; 4],
            },
            // Left bracket on LATAM: dead acute / dead diaeresis
            KeyLevels {
                evdev: 26,
                cp: ['´' as u32, '¨' as u32, 0, 0],
                dead: [true, true, false, false],
            },
            // Equal key on LATAM: ¿ / ¡
            KeyLevels {
                evdev: 13,
                cp: ['¿' as u32, '¡' as u32, 0, 0],
                dead: [false; 4],
            },
            // ISO section key (0x0A -> evdev 86): ° / | / ¬
            KeyLevels {
                evdev: 86,
                cp: ['|' as u32, '°' as u32, '¬' as u32, 0],
                dead: [false; 4],
            },
        ];

        let text = build_xkb_keymap(&keys);
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let km = xkb::Keymap::new_from_string(
            &ctx,
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("xkbcommon must compile generated keymap");

        let mut st = xkb::State::new(&km);

        // Unshifted ñ
        assert_eq!(st.key_get_utf8(xkb::Keycode::new(39 + 8)), "ñ");
        // Unshifted ¿
        assert_eq!(st.key_get_utf8(xkb::Keycode::new(13 + 8)), "¿");
        // Dead acute on evdev 26
        assert_eq!(
            st.key_get_one_sym(xkb::Keycode::new(26 + 8)),
            xkb::Keysym::dead_acute
        );

        // Shift + ñ -> Ñ, Shift + ¿ -> ¡
        st.update_key(xkb::Keycode::new(42 + 8), xkb::KeyDirection::Down);
        assert_eq!(st.key_get_utf8(xkb::Keycode::new(39 + 8)), "Ñ");
        assert_eq!(st.key_get_utf8(xkb::Keycode::new(13 + 8)), "¡");
        st.update_key(xkb::Keycode::new(42 + 8), xkb::KeyDirection::Up);

        // Caps Lock + ñ -> Ñ (FOUR_LEVEL_ALPHABETIC)
        st.update_key(xkb::Keycode::new(58 + 8), xkb::KeyDirection::Down);
        st.update_key(xkb::Keycode::new(58 + 8), xkb::KeyDirection::Up);
        assert_eq!(st.key_get_utf8(xkb::Keycode::new(39 + 8)), "Ñ");
        st.update_key(xkb::Keycode::new(58 + 8), xkb::KeyDirection::Down);
        st.update_key(xkb::Keycode::new(58 + 8), xkb::KeyDirection::Up);

        // Right Alt (AltGr, evdev 100) + Q -> @
        st.update_key(xkb::Keycode::new(100 + 8), xkb::KeyDirection::Down);
        assert_eq!(st.key_get_utf8(xkb::Keycode::new(16 + 8)), "@");
        st.update_key(xkb::Keycode::new(100 + 8), xkb::KeyDirection::Up);

        // Left Alt (evdev 56) activates Alt modifier
        st.update_key(xkb::Keycode::new(56 + 8), xkb::KeyDirection::Down);
        assert!(st.mod_name_is_active(xkb::MOD_NAME_ALT, xkb::STATE_MODS_EFFECTIVE));
        st.update_key(xkb::Keycode::new(56 + 8), xkb::KeyDirection::Up);

        // Control_L (evdev 29) activates Control modifier
        st.update_key(xkb::Keycode::new(29 + 8), xkb::KeyDirection::Down);
        assert!(st.mod_name_is_active(xkb::MOD_NAME_CTRL, xkb::STATE_MODS_EFFECTIVE));
        st.update_key(xkb::Keycode::new(29 + 8), xkb::KeyDirection::Up);

        // Super_L (evdev 125) + Space (evdev 57)
        st.update_key(xkb::Keycode::new(125 + 8), xkb::KeyDirection::Down);
        assert!(st.mod_name_is_active(xkb::MOD_NAME_LOGO, xkb::STATE_MODS_EFFECTIVE));
        assert_eq!(
            st.key_get_one_sym(xkb::Keycode::new(57 + 8)),
            xkb::Keysym::space
        );
        st.update_key(xkb::Keycode::new(125 + 8), xkb::KeyDirection::Up);
    }
}
