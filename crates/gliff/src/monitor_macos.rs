//! macOS header controls for driving another machine's keyboard and mouse
//! across this Mac's screen edges (`control_btn` + `monitor_settings_btn`).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::sync::mpsc;
use std::time::Duration;

use adw::prelude::*;
use gtk4::{self as gtk, glib};
use libadwaita as adw;
use serde::{Deserialize, Serialize};

use crate::awdl_macos::{AwdlGuard, EnableError};
use crate::control_macos::{self, Report, Side};
use crate::tray_macos::{Tray, TrayAction};
use crate::{App, Config};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `left`, `right`, `above` or `below` this Mac's screens.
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

impl Settings {
    fn valid(&self) -> bool {
        Side::parse(&self.side).is_some()
    }
}

const SIDES: [(&str, &str, i32, i32); 4] = [
    ("above", "Above", 1, 0),
    ("left", "Left", 0, 1),
    ("right", "Right", 2, 1),
    ("below", "Below", 1, 2),
];

struct Driven {
    id: u64,
    side: String,
    connected: bool,
    error: Option<String>,
    _handle: control_macos::Handle,
}

pub struct Controller {
    ui: Weak<App>,
    control_button: gtk::Button,
    settings_button: gtk::Button,
    hide_button: gtk::Button,
    wifi_button: RefCell<Option<gtk::ToggleButton>>,
    awdl: RefCell<Option<AwdlGuard>>,
    wifi_busy: Cell<bool>,
    wifi_syncing: Cell<bool>,
    tray: RefCell<Option<Tray>>,
    chosen: RefCell<Option<String>>,
    driven: RefCell<BTreeMap<String, Driven>>,
    next_id: Cell<u64>,
    closing: Cell<bool>,
}

impl Controller {
    pub fn install(
        ui: &Rc<App>,
        monitor_btn: &gtk::Button,
        settings: &gtk::Button,
        control_button: &gtk::Button,
        hide_button: &gtk::Button,
        sound_button: &gtk::ToggleButton,
    ) -> Rc<Self> {
        // macOS acts as a receiver for `use-as-screen` (via `gliff --stdio`)
        // and as a controller for driving external machines across screen edges.
        monitor_btn.set_visible(false);
        hide_button.set_visible(false);
        sound_button.set_visible(false);
        control_button.set_visible(true);
        settings.set_visible(true);

        let this = Rc::new(Self {
            ui: Rc::downgrade(ui),
            control_button: control_button.clone(),
            settings_button: settings.clone(),
            hide_button: hide_button.clone(),
            wifi_button: RefCell::new(None),
            awdl: RefCell::new(None),
            wifi_busy: Cell::new(false),
            wifi_syncing: Cell::new(false),
            tray: RefCell::new(None),
            chosen: RefCell::new(None),
            driven: RefCell::new(BTreeMap::new()),
            next_id: Cell::new(0),
            closing: Cell::new(false),
        });

        let weak = Rc::downgrade(&this);
        hide_button.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                c.hide_window();
            }
        });

        let weak = Rc::downgrade(&this);
        settings.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                let selected = c.selected();
                c.configure(selected, false);
            }
        });

        let weak = Rc::downgrade(&this);
        control_button.connect_clicked(move |_| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            let Some(name) = c.selected() else {
                c.note("Select a machine's tab first.");
                return;
            };
            if c.drives(&name) {
                c.stop_control(&name);
                return;
            }
            match c.saved(&name).filter(Settings::valid) {
                Some(settings) => c.start_control(name, &settings),
                None => c.configure(Some(name), true),
            }
        });

        let weak = Rc::downgrade(&this);
        ui.window.connect_close_request(move |_| {
            if let Some(c) = weak.upgrade() {
                c.closing.set(true);
                c.tray.borrow_mut().take();
                c.driven.borrow_mut().clear();
                c.awdl.borrow_mut().take();
            }
            glib::Propagation::Proceed
        });

        if let Some(app) = ui.window.application() {
            let weak = Rc::downgrade(&this);
            app.connect_shutdown(move |_| {
                if let Some(c) = weak.upgrade() {
                    c.closing.set(true);
                    c.tray.borrow_mut().take();
                    c.driven.borrow_mut().clear();
                    c.awdl.borrow_mut().take();
                }
            });
        }

        this.update_control_button();
        this
    }

    pub fn install_low_latency_wifi(self: &Rc<Self>, header: &adw::HeaderBar) {
        let btn = gtk::ToggleButton::builder()
            .icon_name("network-wireless-symbolic")
            .build();
        header.pack_end(&btn);
        *self.wifi_button.borrow_mut() = Some(btn.clone());

        if let Some(ui) = self.ui.upgrade() {
            if Config::load(&ui.config_path).low_latency_wifi {
                if let Some(guard) = AwdlGuard::try_start_silent() {
                    *self.awdl.borrow_mut() = Some(guard);
                }
            }
        }
        self.sync_wifi_ui();

        let weak = Rc::downgrade(self);
        btn.connect_toggled(move |b| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            if c.wifi_syncing.get() {
                return;
            }
            c.set_low_latency_wifi(b.is_active());
        });
    }

    fn low_latency_wifi_active(&self) -> bool {
        self.awdl.borrow().is_some()
    }

    fn sync_wifi_ui(&self) {
        let active = self.low_latency_wifi_active();
        let busy = self.wifi_busy.get();
        if let Some(btn) = self.wifi_button.borrow().as_ref() {
            self.wifi_syncing.set(true);
            btn.set_active(active);
            btn.set_sensitive(!busy);
            if active {
                btn.add_css_class("suggested-action");
                btn.set_tooltip_text(Some(
                    "Low-Latency Wi-Fi active (macOS AWDL/AirDrop paused) — restores automatically when Gliff closes",
                ));
            } else {
                btn.remove_css_class("suggested-action");
                btn.set_tooltip_text(Some(
                    "Low-Latency Wi-Fi (macOS): pause AirDrop/AWDL Wi-Fi scans while Gliff is open to stop mouse stutter",
                ));
            }
            self.wifi_syncing.set(false);
        }
        if let Some(tray) = self.tray.borrow().as_ref() {
            tray.set_low_latency_wifi(active);
        }
    }

    fn save_low_latency_wifi(&self, enabled: bool) {
        if let Some(ui) = self.ui.upgrade() {
            crate::update_config(&ui, |c| {
                c.low_latency_wifi = enabled;
            });
        }
    }

    fn set_low_latency_wifi(self: &Rc<Self>, want: bool) {
        if self.wifi_busy.get() {
            self.sync_wifi_ui();
            return;
        }
        if !want {
            if let Some(guard) = self.awdl.borrow_mut().take() {
                guard.stop_and_restore();
            }
            self.save_low_latency_wifi(false);
            self.sync_wifi_ui();
            self.note("Low-Latency Wi-Fi off — AirDrop/AWDL restored.");
            return;
        }
        if self.awdl.borrow().is_some() {
            self.save_low_latency_wifi(true);
            self.sync_wifi_ui();
            return;
        }

        self.wifi_busy.set(true);
        self.sync_wifi_ui();
        let (tx, rx) = mpsc::sync_channel::<Result<AwdlGuard, EnableError>>(1);
        let _ = std::thread::Builder::new()
            .name("gliff-awdl-enable".into())
            .spawn(move || {
                let _ = tx.send(AwdlGuard::enable_interactive());
            });

        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(80), move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(mpsc::TryRecvError::Disconnected) => {
                    this.wifi_busy.set(false);
                    this.sync_wifi_ui();
                    glib::ControlFlow::Break
                }
                Ok(res) => {
                    this.wifi_busy.set(false);
                    if this.closing.get() {
                        drop(res);
                        return glib::ControlFlow::Break;
                    }
                    match res {
                        Ok(guard) => {
                            *this.awdl.borrow_mut() = Some(guard);
                            this.save_low_latency_wifi(true);
                            this.sync_wifi_ui();
                            this.note(
                                "Low-Latency Wi-Fi active — AirDrop/AWDL paused until Gliff closes.",
                            );
                        }
                        Err(EnableError::Cancelled) => {
                            this.sync_wifi_ui();
                        }
                        Err(EnableError::Failed(err)) => {
                            this.sync_wifi_ui();
                            this.note(&format!("Could not enable Low-Latency Wi-Fi: {err}"));
                        }
                    }
                    glib::ControlFlow::Break
                }
            }
        });
    }

    fn selected(&self) -> Option<String> {
        let ui = self.ui.upgrade()?;
        let active = ui.active.borrow();
        match active.as_ref() {
            Some(s) => s.endpoint.is_listed().then(|| s.name.clone()),
            None => self.chosen(),
        }
    }

    pub fn chosen(&self) -> Option<String> {
        let ui = self.ui.upgrade()?;
        let name = self.chosen.borrow().clone()?;
        crate::tab_names(&ui).contains(&name).then_some(name)
    }

    pub fn choose(&self, name: &str) {
        *self.chosen.borrow_mut() = Some(name.to_owned());
    }

    pub fn unchoose(&self) {
        self.chosen.borrow_mut().take();
    }

    pub fn owns(&self, _name: &str) -> bool {
        false
    }

    pub fn drives(&self, name: &str) -> bool {
        self.driven.borrow().contains_key(name)
    }

    pub fn drives_connected(&self, name: &str) -> bool {
        self.driven.borrow().get(name).is_some_and(|d| d.connected)
    }

    pub fn control_status(&self, name: &str) -> String {
        let driven = self.driven.borrow();
        let Some(d) = driven.get(name) else {
            return String::new();
        };
        if d.connected {
            format!(
                "Controlling {name} — move pointer past {} edge (Shift+Esc returns)",
                d.side
            )
        } else if let Some(err) = &d.error {
            format!("Connecting edge control to {name}…\n{err}")
        } else {
            format!("Starting edge control to {name} ({} edge)…", d.side)
        }
    }

    fn background(&self) -> Vec<String> {
        self.driven
            .borrow()
            .keys()
            .map(|n| format!("controlling {n}"))
            .collect()
    }

    fn hide_window(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let what = self.background();
        if what.is_empty() || self.tray.borrow().is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel::<TrayAction>();
        let status = format!("Gliff — {}", what.join(", "));
        match Tray::show(status, self.low_latency_wifi_active(), tx) {
            Ok(tray) => *self.tray.borrow_mut() = Some(tray),
            Err(e) => {
                self.note(&format!("Cannot hide the window in the menu bar ({e})."));
                return;
            }
        }
        ui.window.set_visible(false);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(c) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if c.tray.borrow().is_none() {
                return glib::ControlFlow::Break;
            }
            loop {
                match rx.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Ok(TrayAction::ShowWindow) | Err(mpsc::TryRecvError::Disconnected) => {
                        c.show_window();
                        return glib::ControlFlow::Break;
                    }
                    Ok(TrayAction::NewWindow) => {
                        let _ = std::process::Command::new("/usr/bin/open")
                            .args(["-n", "-b", "com.omacom.gliff"])
                            .spawn();
                    }
                    Ok(TrayAction::StopControl) => {
                        c.stop();
                        c.show_window();
                        return glib::ControlFlow::Break;
                    }
                    Ok(TrayAction::ToggleLowLatencyWifi) => {
                        c.set_low_latency_wifi(!c.low_latency_wifi_active());
                    }
                    Ok(TrayAction::Quit) => {
                        c.stop();
                        c.awdl.borrow_mut().take();
                        c.show_window();
                        if let Some(ui) = c.ui.upgrade() {
                            ui.window.close();
                        }
                        return glib::ControlFlow::Break;
                    }
                }
            }
        });
    }

    fn show_window(&self) {
        let tray = self.tray.borrow_mut().take();
        if tray.is_none() {
            return;
        }
        drop(tray);
        if let Some(ui) = self.ui.upgrade() {
            ui.window.set_visible(true);
            ui.window.present();
        }
    }

    pub fn stop_listening(&self, _name: &str) {}

    pub fn update_control_button(&self) {
        let background = !self.background().is_empty();
        self.hide_button.set_visible(background);
        if !background {
            self.show_window();
        }
        let selected = self.selected();
        let driving = selected.as_deref().is_some_and(|n| self.drives(n));
        self.control_button.set_icon_name(if driving {
            crate::STOP_ICON
        } else {
            "input-mouse-symbolic"
        });
        if driving {
            self.control_button.add_css_class("suggested-action");
            self.control_button
                .set_tooltip_text(Some("Stop controlling this machine's keyboard and mouse"));
        } else {
            self.control_button.remove_css_class("suggested-action");
            self.control_button.set_tooltip_text(Some(
                "Control this machine's keyboard and mouse across the screen edge",
            ));
        }
        self.settings_button.set_sensitive(true);
    }

    pub fn cancel_check(&self, _name: &str) {}

    pub fn stop_control(&self, name: &str) {
        if self.driven.borrow_mut().remove(name).is_some() {
            self.update_control_button();
            if let Some(ui) = self.ui.upgrade() {
                crate::refresh_tabs(&ui);
                if self.chosen().as_deref() == Some(name) {
                    crate::show_status(&ui, "Stopped controlling keyboard and mouse");
                }
            }
        }
    }

    pub fn stop(&self) {
        self.driven.borrow_mut().clear();
        self.update_control_button();
    }

    fn saved(&self, name: &str) -> Option<Settings> {
        let ui = self.ui.upgrade()?;
        let config = Config::load(&ui.config_path);
        config.monitors.get(name).cloned()
    }

    fn save(&self, name: &str, settings: &Settings) {
        if let Some(ui) = self.ui.upgrade() {
            crate::update_config(&ui, |c| {
                c.monitors.insert(name.to_owned(), settings.clone());
            });
        }
    }

    fn note(&self, text: &str) {
        if let Some(ui) = self.ui.upgrade() {
            crate::show_hint(&ui, text);
        }
    }

    fn configure(self: &Rc<Self>, name: Option<String>, start_after: bool) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let initial = name
            .as_deref()
            .and_then(|n| self.saved(n))
            .unwrap_or_default();
        let (heading, body) = match &name {
            Some(n) => (
                format!("Where is {n}?"),
                "Pick which edge of this Mac your pointer crosses to control that machine.",
            ),
            None => (
                "macOS Settings".to_owned(),
                "Configure macOS network latency options for Gliff.",
            ),
        };
        let dialog = adw::AlertDialog::new(Some(&heading), Some(body));

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(6)
            .build();

        let chosen_side = Rc::new(RefCell::new(if Side::parse(&initial.side).is_some() {
            initial.side.clone()
        } else {
            "right".to_owned()
        }));

        if name.is_some() {
            let grid = gtk::Grid::builder()
                .row_spacing(6)
                .column_spacing(6)
                .halign(gtk::Align::Center)
                .build();
            let center = gtk::Label::builder()
                .label("This Mac")
                .css_classes(["dim-label"])
                .margin_start(8)
                .margin_end(8)
                .build();
            grid.attach(&center, 1, 1, 1, 1);

            let mut group: Option<gtk::ToggleButton> = None;
            for (value, label, col, row) in SIDES {
                let btn = gtk::ToggleButton::with_label(label);
                if let Some(first) = &group {
                    btn.set_group(Some(first));
                } else {
                    group = Some(btn.clone());
                }
                if *chosen_side.borrow() == value {
                    btn.set_active(true);
                }
                let chosen_c = chosen_side.clone();
                btn.connect_toggled(move |b| {
                    if b.is_active() {
                        *chosen_c.borrow_mut() = value.to_owned();
                    }
                });
                grid.attach(&btn, col, row, 1, 1);
            }
            content.append(&grid);
            content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }

        let wifi_row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(12)
            .valign(gtk::Align::Center)
            .build();
        let wifi_labels = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .hexpand(true)
            .build();
        let wifi_title = gtk::Label::builder()
            .label("Low-Latency Wi-Fi (Pause AWDL)")
            .halign(gtk::Align::Start)
            .build();
        let wifi_subtitle = gtk::Label::builder()
            .label("Recommended on Wi-Fi: pauses macOS AirDrop/Handoff scans to stop mouse stutter. Restores automatically on quit.")
            .halign(gtk::Align::Start)
            .wrap(true)
            .max_width_chars(36)
            .css_classes(["dim-label", "caption"])
            .build();
        wifi_labels.append(&wifi_title);
        wifi_labels.append(&wifi_subtitle);

        let initial_wifi = self.low_latency_wifi_active();
        let chosen_wifi = Rc::new(Cell::new(initial_wifi));
        let wifi_switch = gtk::Switch::builder()
            .active(initial_wifi)
            .valign(gtk::Align::Center)
            .build();
        let chosen_wifi_c = chosen_wifi.clone();
        wifi_switch.connect_active_notify(move |sw| {
            chosen_wifi_c.set(sw.is_active());
        });
        wifi_row.append(&wifi_labels);
        wifi_row.append(&wifi_switch);
        content.append(&wifi_row);

        dialog.set_extra_child(Some(&content));
        let action_label = if start_after && name.is_some() {
            "Start Controlling"
        } else {
            "Save"
        };
        dialog.add_responses(&[("cancel", "Cancel"), ("ok", action_label)]);
        dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("cancel");

        let this = self.clone();
        glib::spawn_future_local(async move {
            if dialog.choose_future(Some(&ui.window)).await != "ok" || this.closing.get() {
                return;
            }
            if let Some(name) = name {
                let mut next = initial;
                next.side = chosen_side.borrow().clone();
                this.save(&name, &next);
                if start_after || this.drives(&name) {
                    this.start_control(name, &next);
                }
            }
            let want_wifi = chosen_wifi.get();
            if want_wifi != this.low_latency_wifi_active() {
                this.set_low_latency_wifi(want_wifi);
            }
        });
    }

    fn start_control(self: &Rc<Self>, name: String, settings: &Settings) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let Some(side) = Side::parse(&settings.side) else {
            return;
        };
        if gliff_foreign::Target::parse(&name).is_some() {
            self.note("Edge control on macOS currently supports Gliff SSH hosts (user@host).");
            return;
        }

        // Stop any running video session for this tab so we drive it directly
        // without mirroring its screen.
        if crate::find_session(&ui, &name).is_some() {
            crate::stop_session(&ui, &name);
        }
        self.choose(&name);

        // Replace any existing edge-control link on the same machine or edge.
        self.driven
            .borrow_mut()
            .retain(|k, d| k != &name && d.side != settings.side);

        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        let (tx, rx) = mpsc::channel::<Report>();
        let server_bin = ui.cli.server_bin.clone();
        let keymap = ui.keymap.clone();
        let handle = match control_macos::Handle::spawn(side, name.clone(), server_bin, keymap, tx)
        {
            Ok(h) => h,
            Err(e) => {
                self.note(&format!("Could not start edge control: {e}"));
                return;
            }
        };

        self.driven.borrow_mut().insert(
            name.clone(),
            Driven {
                id,
                side: settings.side.clone(),
                connected: false,
                error: None,
                _handle: handle,
            },
        );
        self.update_control_button();
        crate::refresh_tabs(&ui);
        crate::show_status(&ui, &self.control_status(&name));

        let weak = Rc::downgrade(self);
        let machine = name;
        glib::timeout_add_local(Duration::from_millis(120), move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if this.closing.get() {
                return glib::ControlFlow::Break;
            }
            while let Ok(report) = rx.try_recv() {
                let mut ended = false;
                let mut end_err = None;
                {
                    let mut map = this.driven.borrow_mut();
                    let Some(d) = map.get_mut(&machine) else {
                        return glib::ControlFlow::Break;
                    };
                    if d.id != id {
                        return glib::ControlFlow::Break;
                    }
                    match report {
                        Report::Connected => {
                            d.connected = true;
                            d.error = None;
                        }
                        Report::Disconnected { error } => {
                            d.connected = false;
                            d.error = error;
                        }
                        Report::Ended { error } => {
                            ended = true;
                            end_err = error;
                        }
                    }
                }
                if ended {
                    this.driven.borrow_mut().remove(&machine);
                    this.update_control_button();
                    if let Some(ui) = this.ui.upgrade() {
                        crate::refresh_tabs(&ui);
                        if let Some(err) = end_err {
                            crate::show_status(&ui, &err);
                            this.note(&err);
                        }
                    }
                    return glib::ControlFlow::Break;
                }
                this.update_control_button();
                if let Some(ui) = this.ui.upgrade() {
                    crate::refresh_tabs(&ui);
                    if this.chosen().as_deref() == Some(machine.as_str()) {
                        crate::show_status(&ui, &this.control_status(&machine));
                    }
                }
            }
            if this
                .driven
                .borrow()
                .get(&machine)
                .is_none_or(|d| d.id != id)
            {
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }
}
