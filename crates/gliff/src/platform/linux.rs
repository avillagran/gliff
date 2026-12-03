#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(super) fn linux_keycode_to_evdev(keycode: u32) -> Option<u32> {
    Some(keycode.saturating_sub(8))
}

#[cfg(target_os = "linux")]
use gtk4::gdk;
#[cfg(target_os = "linux")]
use libadwaita::{self as adw, prelude::*};

#[cfg(target_os = "linux")]
pub struct ShortcutInhibitor;

#[cfg(target_os = "linux")]
impl ShortcutInhibitor {
    pub fn new(
        window: &adw::ApplicationWindow,
        _send: impl Fn(u32, bool, Option<u32>) + 'static,
    ) -> Self {
        // Wayland answers asynchronously and the compositor may refuse.
        window.connect_realize(|window| {
            if let Some(toplevel) = window.surface().and_downcast::<gdk::Toplevel>() {
                toplevel.connect_shortcuts_inhibited_notify(|t| {
                    tracing::info!(
                        inhibited = t.is_shortcuts_inhibited(),
                        "compositor shortcut inhibit"
                    );
                });
            }
        });
        Self
    }

    pub fn inhibit(&self, window: &adw::ApplicationWindow) {
        if let Some(toplevel) = window.surface().and_downcast::<gdk::Toplevel>() {
            toplevel.inhibit_system_shortcuts(None::<&gdk::Event>);
        }
    }

    pub fn restore(&self, window: &adw::ApplicationWindow) {
        if let Some(toplevel) = window.surface().and_downcast::<gdk::Toplevel>() {
            toplevel.restore_system_shortcuts();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xkb_hardware_codes_are_offset_evdev_codes() {
        for (native, evdev) in [(0, 0), (7, 0), (8, 0), (9, 1), (38, 30), (133, 125)] {
            assert_eq!(linux_keycode_to_evdev(native), Some(evdev));
        }
    }
}
