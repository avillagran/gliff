//! The local keymap to ship to the server, so every key maps the same on
//! both ends. It follows the compositor: a change of keyboard or layout
//! mid-session is sent on.

use std::time::Duration;

use tokio::sync::watch;

/// The current local keymap (xkb text, format v1); empty until the first
/// one arrives, or for good when the compositor cannot be reached.
pub type Keymap = watch::Receiver<String>;

/// How long a new session waits for the first keymap before it lets the
/// server fall back to its default.
pub const FIRST_KEYMAP_WAIT: Duration = Duration::from_secs(1);

#[cfg(target_os = "linux")]
pub fn watch() -> Keymap {
    let (tx, rx) = watch::channel(String::new());
    let sink = Box::new(move |text: String| {
        tracing::debug!(bytes = text.len(), "local keymap changed");
        tx.send_replace(text);
    });
    if let Err(e) = hypr_input::watch_keymap(hypr_input::Target::default(), sink) {
        tracing::warn!(error = %e, "cannot follow the local keymap; server will default to us");
    }
    rx
}

#[cfg(target_os = "macos")]
pub fn watch() -> Keymap {
    use std::ffi::c_void;

    use crate::keymap_xkb::{build_xkb_keymap, KeyLevels, MACOS_PRINTABLE_KEYS};

    type LayoutChangedFn = unsafe extern "C" fn(*mut c_void);

    extern "C" {
        fn gliff_macos_snapshot_layout(
            keycodes: *const u16,
            count: usize,
            out_cp: *mut u32,
            out_dead: *mut u8,
        ) -> bool;
        fn gliff_macos_watch_layout_changes(cb: LayoutChangedFn, ctx: *mut c_void);
    }

    fn snapshot_xkb() -> Option<String> {
        let count = MACOS_PRINTABLE_KEYS.len();
        let carbon: Vec<u16> = MACOS_PRINTABLE_KEYS.iter().map(|&(c, _)| c).collect();
        let mut cps = vec![0u32; count * 4];
        let mut deads = vec![0u8; count * 4];
        // SAFETY: Called on the main thread with properly sized output buffers.
        let ok = unsafe {
            gliff_macos_snapshot_layout(
                carbon.as_ptr(),
                count,
                cps.as_mut_ptr(),
                deads.as_mut_ptr(),
            )
        };
        if !ok {
            return None;
        }
        let keys: Vec<KeyLevels> = MACOS_PRINTABLE_KEYS
            .iter()
            .enumerate()
            .map(|(i, &(_, evdev))| KeyLevels {
                evdev,
                cp: [
                    cps[i * 4],
                    cps[i * 4 + 1],
                    cps[i * 4 + 2],
                    cps[i * 4 + 3],
                ],
                dead: [
                    deads[i * 4] != 0,
                    deads[i * 4 + 1] != 0,
                    deads[i * 4 + 2] != 0,
                    deads[i * 4 + 3] != 0,
                ],
            })
            .collect();
        Some(build_xkb_keymap(&keys))
    }

    unsafe extern "C" fn on_layout_changed(ctx: *mut c_void) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: `ctx` is a leaked process-lifetime `watch::Sender<String>`.
        let tx = unsafe { &*(ctx as *const watch::Sender<String>) };
        if let Some(text) = snapshot_xkb() {
            tracing::debug!(bytes = text.len(), "macOS keyboard layout changed");
            tx.send_replace(text);
        }
    }

    let initial = snapshot_xkb().unwrap_or_default();
    let (tx, rx) = watch::channel(initial);
    let tx_ptr = Box::into_raw(Box::new(tx)) as *mut c_void;
    // SAFETY: Registers a main-thread distributed notification observer for
    // macOS keyboard input source changes.
    unsafe { gliff_macos_watch_layout_changes(on_layout_changed, tx_ptr) };
    rx
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn watch() -> Keymap {
    let (_, rx) = watch::channel(String::new());
    rx
}

#[cfg(all(test, not(any(target_os = "linux", target_os = "macos"))))]
#[test]
fn default_keymap_does_not_keep_the_receiver_waiting() {
    let keymap = watch();
    assert!(keymap.borrow().is_empty());
    assert!(keymap.has_changed().is_err());
}
