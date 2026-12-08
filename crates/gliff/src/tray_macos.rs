//! Native macOS menu bar tray icon (`NSStatusItem` + `NSMenu`) shown while the
//! Gliff window is hidden in the background during edge control.

use std::ffi::{c_char, c_void, CString};
use std::sync::mpsc::Sender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    NewWindow,
    StopControl,
    Quit,
    ToggleLowLatencyWifi,
}

type GliffTrayActionFn = unsafe extern "C" fn(i32, *mut c_void);

extern "C" {
    fn gliff_tray_show(
        status: *const c_char,
        low_latency_wifi: bool,
        on_action: GliffTrayActionFn,
        ctx: *mut c_void,
    ) -> bool;
    fn gliff_tray_set_low_latency_wifi(enabled: bool);
    fn gliff_tray_hide();
}

unsafe extern "C" fn on_tray_action(raw: i32, ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let action = match raw {
        1 => TrayAction::ShowWindow,
        2 => TrayAction::NewWindow,
        3 => TrayAction::StopControl,
        4 => TrayAction::Quit,
        5 => TrayAction::ToggleLowLatencyWifi,
        _ => return,
    };
    // SAFETY: `ctx` is a valid `Box<Sender<TrayAction>>` created in `Tray::show`
    // and only freed in `Tray::drop` after `gliff_tray_hide` detaches the
    // status item and notification observer on the same main thread.
    let tx = unsafe { &*(ctx as *const Sender<TrayAction>) };
    let _ = tx.send(action);
}

/// The macOS menu bar icon, visible while this value lives.
pub struct Tray {
    ctx: *mut Sender<TrayAction>,
}

impl Tray {
    /// Show a menu bar icon with `status` and menu actions sent on `actions`.
    pub fn show(
        status: String,
        low_latency_wifi: bool,
        actions: Sender<TrayAction>,
    ) -> Result<Self, String> {
        let sanitized = status.replace('\0', " ");
        let c_status = CString::new(sanitized).map_err(|e| e.to_string())?;
        let ctx = Box::into_raw(Box::new(actions));
        // SAFETY: Called on the AppKit/GTK main thread with valid C string,
        // callback, and heap-allocated context pointer.
        let ok = unsafe {
            gliff_tray_show(
                c_status.as_ptr(),
                low_latency_wifi,
                on_tray_action,
                ctx.cast(),
            )
        };
        if !ok {
            // SAFETY: `gliff_tray_show` failed and retained no reference to `ctx`.
            unsafe { drop(Box::from_raw(ctx)) };
            return Err("macOS could not create a menu bar status item".into());
        }
        Ok(Self { ctx })
    }

    pub fn set_low_latency_wifi(&self, enabled: bool) {
        // SAFETY: Dispatches menu item state update to the AppKit main queue.
        unsafe { gliff_tray_set_low_latency_wifi(enabled) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: Detaches the status item, menu target, and distributed
        // notification observer on the main thread before freeing `self.ctx`.
        unsafe {
            gliff_tray_hide();
            drop(Box::from_raw(self.ctx));
        }
    }
}
