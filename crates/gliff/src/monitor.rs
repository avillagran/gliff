//! Header screen/edge-control controller:
//! - Linux: Hyprland use-as-screen + edge-control + sound + tray (`monitor_linux`)
//! - macOS: CoreGraphics `CGEventTap` edge-control + side settings (`monitor_macos`)
//! - Other platforms: hidden stub

#[cfg(target_os = "linux")]
pub use crate::monitor_linux::{Controller, Settings};
#[cfg(target_os = "macos")]
pub use crate::monitor_macos::{Controller, Settings};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub use stub::{Controller, Settings};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod stub {
    use std::rc::Rc;

    use gtk4 as gtk;
    use gtk4::prelude::*;
    use serde::{Deserialize, Serialize};

    use crate::App;

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct Settings {
        pub side: String,
        pub alignment: String,
        pub sound: bool,
        #[serde(skip_serializing_if = "String::is_empty")]
        receiver: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        output: String,
    }

    impl Default for Settings {
        fn default() -> Self {
            Self {
                side: "right".into(),
                alignment: "start".into(),
                sound: false,
                receiver: String::new(),
                output: String::new(),
            }
        }
    }

    pub struct Controller;

    impl Controller {
        pub fn install(
            _ui: &Rc<App>,
            monitor_btn: &gtk::Button,
            monitor_settings_btn: &gtk::Button,
            control_btn: &gtk::Button,
            hide_btn: &gtk::Button,
            sound_btn: &gtk::ToggleButton,
        ) -> Rc<Self> {
            monitor_btn.set_visible(false);
            monitor_settings_btn.set_visible(false);
            control_btn.set_visible(false);
            hide_btn.set_visible(false);
            sound_btn.set_visible(false);
            Rc::new(Self)
        }

        pub fn chosen(&self) -> Option<String> {
            None
        }

        pub fn choose(&self, _name: &str) {}

        pub fn unchoose(&self) {}

        pub fn owns(&self, _name: &str) -> bool {
            false
        }

        pub fn drives(&self, _name: &str) -> bool {
            false
        }

        pub fn drives_connected(&self, _name: &str) -> bool {
            false
        }

        pub fn control_status(&self, _name: &str) -> String {
            String::new()
        }

        pub fn update_control_button(&self) {}

        pub fn stop_listening(&self, _name: &str) {}

        pub fn cancel_check(&self, _name: &str) {}

        pub fn stop_control(&self, _name: &str) {}

        pub fn stop(&self) {}
    }
}
