use gtk4::gdk::Key;

use super::{gdk_key_to_evdev, KEY_LEFTMETA, KEY_RIGHTMETA};

/// Cocoa keyboard events carry Carbon virtual key codes.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn macos_keycode_to_evdev(keycode: u32, key: Key) -> Option<u32> {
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
mod shortcuts {
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::ffi::c_void;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use gtk4::gdk::Key;
    use gtk4::glib;
    use libadwaita::{self as adw, prelude::*};

    use super::macos_keycode_to_evdev;

    type CFMachPortRef = *mut c_void;
    type CFRunLoopRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CGEventTapProxy = *mut c_void;
    type CGEventRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CGEventTapCallBack =
        unsafe extern "C" fn(CGEventTapProxy, u32, CGEventRef, *mut c_void) -> CGEventRef;

    const K_CG_SESSION_EVENT_TAP: u32 = 1;
    const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

    const K_CG_EVENT_NULL: u32 = 0;
    const K_CG_EVENT_KEY_DOWN: u32 = 10;
    const K_CG_EVENT_KEY_UP: u32 = 11;
    const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
    const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

    const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
    const K_CG_FLAG_CONTROL: u64 = 0x0004_0000;
    const K_CG_FLAG_COMMAND: u64 = 0x0010_0000;

    extern "C" {
        static kCFRunLoopCommonModes: CFStringRef;
        fn AXIsProcessTrusted() -> bool;
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> CFMachPortRef;
        fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
        fn CGEventSetType(event: CGEventRef, ev_type: u32);
        fn CGEventGetFlags(event: CGEventRef) -> u64;
        fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
        fn CFMachPortCreateRunLoopSource(
            allocator: *const c_void,
            port: CFMachPortRef,
            order: isize,
        ) -> CFRunLoopSourceRef;
        fn CFMachPortInvalidate(port: CFMachPortRef);
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRun();
        fn CFRunLoopStop(rl: CFRunLoopRef);
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    struct Shared {
        inhibited: AtomicBool,
        focused: AtomicBool,
        woken: AtomicBool,
        pending: Mutex<Vec<(u32, bool)>>,
    }

    struct TapState {
        shared: Arc<Shared>,
        tap_port: CFMachPortRef,
        swallowed: BTreeSet<u32>,
    }

    fn is_system_shortcut(keycode: u32, flags: u64) -> bool {
        let cmd = (flags & K_CG_FLAG_COMMAND) != 0;
        let ctrl_arrow =
            (flags & K_CG_FLAG_CONTROL) != 0 && matches!(keycode, 0x7b | 0x7c | 0x7d | 0x7e);
        cmd || ctrl_arrow
    }

    unsafe extern "C" fn shortcut_tap_callback(
        _proxy: CGEventTapProxy,
        ev_type: u32,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef {
        if user_info.is_null() {
            return event;
        }
        // SAFETY: `user_info` points to `TapState` owned by the tap thread for
        // the lifetime of `CFRunLoopRun`.
        let state = unsafe { &mut *(user_info as *mut TapState) };

        if ev_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || ev_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            state.swallowed.clear();
            if !state.tap_port.is_null() {
                // SAFETY: Re-enables our own live mach port tap.
                unsafe { CGEventTapEnable(state.tap_port, true) };
            }
            return event;
        }

        let active = state.shared.inhibited.load(Ordering::Acquire)
            && state.shared.focused.load(Ordering::Acquire);

        // SAFETY: Valid `CGEventRef` delivered to our event tap callback.
        let (keycode, flags) = unsafe {
            (
                CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u32,
                CGEventGetFlags(event),
            )
        };

        let intercept = match ev_type {
            K_CG_EVENT_KEY_DOWN => {
                if active && is_system_shortcut(keycode, flags) {
                    state.swallowed.insert(keycode);
                    true
                } else {
                    false
                }
            }
            K_CG_EVENT_KEY_UP => {
                if state.swallowed.remove(&keycode) {
                    true
                } else {
                    active && is_system_shortcut(keycode, flags)
                }
            }
            _ => false,
        };

        if !intercept {
            return event;
        }

        if let Some(evdev) = macos_keycode_to_evdev(keycode, Key::VoidSymbol) {
            let pressed = ev_type == K_CG_EVENT_KEY_DOWN;
            state
                .shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((evdev, pressed));
            state.shared.woken.store(true, Ordering::Release);
        }

        // SAFETY: Valid `CGEventRef`; nullifying type ensures macOS does not
        // run Spotlight (Cmd+Space), App Switcher (Cmd+Tab), Cmd+Q, etc.
        unsafe { CGEventSetType(event, K_CG_EVENT_NULL) };
        std::ptr::null_mut()
    }

    struct TapThread {
        run_loop: Arc<Mutex<Option<usize>>>,
        join: Option<JoinHandle<()>>,
    }

    impl TapThread {
        fn start(shared: Arc<Shared>) -> Option<Self> {
            // SAFETY: Silent Accessibility check (never prompts on viewer startup).
            if !unsafe { AXIsProcessTrusted() } {
                return None;
            }
            let run_loop = Arc::new(Mutex::new(None::<usize>));
            let rl_slot = run_loop.clone();
            let join = std::thread::Builder::new()
                .name("gliff-macos-shortcuts".into())
                .spawn(move || {
                    let mask: u64 = (1 << K_CG_EVENT_KEY_DOWN) | (1 << K_CG_EVENT_KEY_UP);
                    let mut state = Box::new(TapState {
                        shared,
                        tap_port: std::ptr::null_mut(),
                        swallowed: BTreeSet::new(),
                    });
                    let state_ptr = (&mut *state as *mut TapState) as *mut c_void;
                    // SAFETY: Valid callback, bitmask, and pinned `TapState`
                    // alive for the entire duration of `CFRunLoopRun`.
                    let tap = unsafe {
                        CGEventTapCreate(
                            K_CG_SESSION_EVENT_TAP,
                            K_CG_HEAD_INSERT_EVENT_TAP,
                            K_CG_EVENT_TAP_OPTION_DEFAULT,
                            mask,
                            shortcut_tap_callback,
                            state_ptr,
                        )
                    };
                    if tap.is_null() {
                        return;
                    }
                    state.tap_port = tap;
                    // SAFETY: Valid mach port and current thread's CFRunLoop.
                    unsafe {
                        let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
                        let rl = CFRunLoopGetCurrent();
                        CFRetain(rl);
                        *rl_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(rl as usize);
                        CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
                        CGEventTapEnable(tap, true);
                        CFRunLoopRun();
                        CGEventTapEnable(tap, false);
                        CFMachPortInvalidate(tap);
                        CFRelease(source);
                        CFRelease(tap);
                        *rl_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        CFRelease(rl);
                    }
                })
                .ok()?;
            Some(Self {
                run_loop,
                join: Some(join),
            })
        }
    }

    impl Drop for TapThread {
        fn drop(&mut self) {
            if let Some(rl_addr) = *self.run_loop.lock().unwrap_or_else(|e| e.into_inner()) {
                // SAFETY: Valid retained CFRunLoopRef from the tap thread.
                unsafe { CFRunLoopStop(rl_addr as CFRunLoopRef) };
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    pub struct ShortcutInhibitor {
        shared: Arc<Shared>,
        tap: RefCell<Option<TapThread>>,
    }

    impl ShortcutInhibitor {
        pub fn new(
            window: &adw::ApplicationWindow,
            send: impl Fn(u32, bool, Option<u32>) + 'static,
        ) -> Self {
            let send = Rc::new(send);
            let shared = Arc::new(Shared {
                inhibited: AtomicBool::new(false),
                focused: AtomicBool::new(window.is_active()),
                woken: AtomicBool::new(false),
                pending: Mutex::new(Vec::new()),
            });

            let shared_for_drain = shared.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(8), move || {
                if shared_for_drain.woken.swap(false, Ordering::AcqRel) {
                    let batch = std::mem::take(
                        &mut *shared_for_drain
                            .pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                    for (code, pressed) in batch {
                        send(code, pressed, None);
                    }
                }
                glib::ControlFlow::Continue
            });

            let focus_shared = shared.clone();
            window.connect_is_active_notify(move |w| {
                focus_shared.focused.store(w.is_active(), Ordering::Release);
            });

            Self {
                shared,
                tap: RefCell::new(None),
            }
        }

        pub fn inhibit(&self, window: &adw::ApplicationWindow) {
            self.shared
                .focused
                .store(window.is_active(), Ordering::Release);
            self.shared.inhibited.store(true, Ordering::Release);
            if self.tap.borrow().is_none() {
                *self.tap.borrow_mut() = TapThread::start(self.shared.clone());
            }
        }

        pub fn restore(&self, _window: &adw::ApplicationWindow) {
            self.shared.inhibited.store(false, Ordering::Release);
            self.shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }
}

#[cfg(target_os = "macos")]
pub use shortcuts::ShortcutInhibitor;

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
