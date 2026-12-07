//! Native macOS menu bar tray icon (`NSStatusItem`) shown while the Gliff
//! window is hidden in the background during edge control.

use std::ffi::{c_char, c_void, CString};
use std::sync::mpsc::Sender;

type GliffTrayClickFn = unsafe extern "C" fn(*mut c_void);

extern "C" {
    fn gliff_tray_show(
        tooltip: *const c_char,
        on_click: GliffTrayClickFn,
        ctx: *mut c_void,
    ) -> bool;
    fn gliff_tray_hide();
}

unsafe extern "C" fn on_tray_click(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is a valid `Box<Sender<()>>` pointer created in `Tray::show`
    // and only freed in `Tray::drop` after `gliff_tray_hide` detaches the
    // status item target on the same main thread.
    let tx = unsafe { &*(ctx as *const Sender<()>) };
    let _ = tx.send(());
}

/// The macOS menu bar icon, visible while this value lives.
pub struct Tray {
    ctx: *mut Sender<()>,
}

impl Tray {
    /// Show a menu bar icon with `tooltip`; clicking it sends on `clicked`.
    pub fn show(tooltip: String, clicked: Sender<()>) -> Result<Self, String> {
        let sanitized = tooltip.replace('\0', " ");
        let c_tip = CString::new(sanitized).map_err(|e| e.to_string())?;
        let ctx = Box::into_raw(Box::new(clicked));
        // SAFETY: Called on the AppKit/GTK main thread with valid C string,
        // callback, and heap-allocated context pointer.
        let ok = unsafe { gliff_tray_show(c_tip.as_ptr(), on_tray_click, ctx.cast()) };
        if !ok {
            // SAFETY: `gliff_tray_show` failed and retained no reference to `ctx`.
            unsafe { drop(Box::from_raw(ctx)) };
            return Err("macOS could not create a menu bar status item".into());
        }
        Ok(Self { ctx })
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: Detaches the status item and target on the main thread before
        // freeing `self.ctx`.
        unsafe {
            gliff_tray_hide();
            drop(Box::from_raw(self.ctx));
        }
    }
}
