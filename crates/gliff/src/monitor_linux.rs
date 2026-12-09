//! The header's screen buttons: use the selected machine as one more screen
//! of this one ([`display`](crate::display)), placed where the user said it
//! stands, or drive it with this computer's pointer and keyboard across that
//! edge ([`control`](crate::control)), and stop either again.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::sync::mpsc;
use std::time::Duration;

use adw::prelude::*;
use gtk4::{self as gtk, glib};
use libadwaita as adw;
use serde::{Deserialize, Serialize};

use crate::control::{self, Report};
use crate::display::{Display, Target};
use crate::remote_install::{self, Outcome};
use crate::sound::{self, AudioDevice, Sound};
use crate::tray::Tray;
use crate::{App, Config};

/// Where a machine's screen stands next to this computer's, per machine in
/// the config.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `left`, `right`, `above` or `below` this computer's screens.
    pub side: String,
    /// `start`, `center` or `end`: which edges line up along that side.
    pub alignment: String,
    /// While driven from here, its sound plays here.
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

const SIDES: [(&str, &str, i32, i32); 4] = [
    ("above", "Above", 1, 0),
    ("left", "Left", 0, 1),
    ("right", "Right", 2, 1),
    ("below", "Below", 1, 2),
];
const ALIGNMENTS: [(&str, &str); 3] = [
    ("start", "Align top or left edges"),
    ("center", "Center"),
    ("end", "Align bottom or right edges"),
];

impl Settings {
    fn valid(&self) -> bool {
        SIDES.iter().any(|(s, ..)| *s == self.side)
            && ALIGNMENTS.iter().any(|(a, _)| *a == self.alignment)
    }

    fn has_receiver(&self) -> bool {
        valid_receiver(&self.receiver) && valid_output(&self.output)
    }
}

fn valid_receiver(text: &str) -> bool {
    let (user, host) = text.split_once('@').unwrap_or(("", text));
    (!text.contains('@') || !user.is_empty())
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && host.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '[' || c == ':')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:[]".contains(&b))
}

fn valid_output(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

type Running = Rc<RefCell<Option<Display>>>;

/// What the settings dialog leads to once saved.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Then {
    Nothing,
    UseScreen,
    Control,
}

/// A machine driven with this computer's pointer and keyboard.
struct Driven {
    /// Tells this run's reports from those of an earlier one.
    id: u64,
    side: String,
    handle: control::Handle,
    connected: bool,
    /// Its sound, while it plays here, with the id that tells this run's end
    /// from that of one stopped earlier.
    sound: Option<(u64, Rc<RefCell<Option<Sound>>>)>,
    /// A login typed with "Remember" on, kept once the machine takes it.
    remember_login: Option<gliff_foreign::Credentials>,
}

struct ListeningStream {
    id: u64,
    device_name: Option<String>,
    sound: Rc<RefCell<Option<Sound>>>,
}

pub struct Controller {
    ui: Weak<App>,
    button: gtk::Button,
    settings_button: gtk::Button,
    /// The machine whose screen is in use, and its display.
    running: RefCell<Option<(String, Running)>>,
    closing: Cell<bool>,
    /// The machine whose screen was used last. Its tab stays the selected
    /// one while no other machine is shown, so the button and the settings
    /// still apply to it after the screen stops.
    chosen: RefCell<Option<String>>,
    message: RefCell<String>,
    control_button: gtk::Button,
    /// The machines driven from this computer's edges, by name.
    driven: RefCell<BTreeMap<String, Driven>>,
    /// Listen-only audio streams for viewed SSH sessions, by tab name (never
    /// muting the remote speakers).
    listening: RefCell<BTreeMap<String, ListeningStream>>,
    /// Device-picker popover anchored to `sound_button` when the remote host
    /// has more than one audio output device.
    audio_popover: RefCell<Option<gtk::Popover>>,
    /// Bumped whenever a new audio-device query starts or the button is reset,
    /// so stale background queries are ignored.
    audio_query_gen: Cell<u64>,
    next_id: Cell<u64>,
    /// Machines being checked, or updated, before they are driven.
    checking: RefCell<BTreeMap<String, u64>>,
    hide_button: gtk::Button,
    /// The tray icon, while the window is hidden in it.
    tray: RefCell<Option<Tray>>,
    sound_button: gtk::ToggleButton,
    /// Set while the code moves the sound button, so its handler only acts
    /// on the user's clicks.
    syncing: Cell<bool>,
}

impl Controller {
    pub fn install(
        ui: &Rc<App>,
        button: &gtk::Button,
        settings: &gtk::Button,
        control_button: &gtk::Button,
        hide_button: &gtk::Button,
        sound_button: &gtk::ToggleButton,
    ) -> Rc<Self> {
        let this = Rc::new(Self {
            ui: Rc::downgrade(ui),
            button: button.clone(),
            settings_button: settings.clone(),
            running: RefCell::new(None),
            closing: Cell::new(false),
            chosen: RefCell::new(None),
            message: RefCell::new(String::new()),
            control_button: control_button.clone(),
            driven: RefCell::new(BTreeMap::new()),
            listening: RefCell::new(BTreeMap::new()),
            audio_popover: RefCell::new(None),
            audio_query_gen: Cell::new(0),
            next_id: Cell::new(0),
            checking: RefCell::default(),
            hide_button: hide_button.clone(),
            tray: RefCell::new(None),
            sound_button: sound_button.clone(),
            syncing: Cell::new(false),
        });
        let weak = Rc::downgrade(&this);
        sound_button.connect_toggled(move |b| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            if c.syncing.get() {
                return;
            }
            let Some(name) = c.selected() else {
                return;
            };
            if c.drives(&name) {
                if b.is_active() {
                    c.start_sound(&name);
                } else {
                    c.stop_sound(&name);
                }
                c.remember_sound(&name, b.is_active());
            } else if let Some(target) = c.viewer_ssh_target(&name) {
                if b.is_active() {
                    c.activate_viewer_audio(&name, &target);
                } else {
                    c.audio_query_gen.set(c.audio_query_gen.get() + 1);
                    c.hide_audio_popover();
                    c.stop_listening(&name);
                }
            }
        });
        let weak = Rc::downgrade(&this);
        hide_button.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                c.hide_window();
            }
        });
        let weak = Rc::downgrade(&this);
        button.connect_clicked(move |_| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            if c.running.borrow().is_some() {
                c.stop();
                return;
            }
            let Some(name) = c.selected() else {
                c.note("Select a machine's tab first.");
                return;
            };
            let detached =
                c.ui.upgrade()
                    .is_some_and(|ui| ui.detached_display.is_some());
            if let Some(Ok(target)) = gliff_foreign::Target::parse(&name).filter(|_| !detached) {
                c.note(&format!(
                    "{name} runs {}, not gliff: it cannot show this computer's apps. \
                     Control it with the mouse button instead.",
                    target.kind.label()
                ));
                return;
            }
            let saved = c.saved(&name);
            match saved
                .filter(|settings| settings.valid() && (!detached || settings.has_receiver()))
            {
                Some(settings) => c.start(name, &settings),
                None => c.configure(name, Then::UseScreen),
            }
        });
        let weak = Rc::downgrade(&this);
        settings.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                match c.selected() {
                    Some(name) => c.configure(name, Then::Nothing),
                    None => c.note("Select a machine's tab first."),
                }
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
                None => c.configure(name, Then::Control),
            }
        });
        // The screen would outlive the window with nothing left to stop it:
        // give it back when the window closes. The server removes its output
        // once ssh is gone, even after this process exits.
        let weak = Rc::downgrade(&this);
        ui.window.connect_close_request(move |_| {
            if let Some(c) = weak.upgrade() {
                c.closing.set(true);
                c.checking.borrow_mut().clear();
                c.stop();
                // Joined here, so each pointer is back before the app goes.
                c.driven.borrow_mut().clear();
                c.hide_audio_popover();
                c.stop_all_listening();
            }
            glib::Propagation::Proceed
        });
        this.refresh();
        this
    }

    /// The machine of the selected tab, when it is reached by name: over
    /// ssh, RDP or RustDesk.
    fn selected(&self) -> Option<String> {
        let ui = self.ui.upgrade()?;
        let active = ui.active.borrow();
        match active.as_ref() {
            Some(s) => s.endpoint.is_listed().then(|| s.name.clone()),
            None => self.chosen(),
        }
    }

    /// The machine whose tab is selected without its session shown.
    pub fn chosen(&self) -> Option<String> {
        let ui = self.ui.upgrade()?;
        let name = self.chosen.borrow().clone()?;
        crate::tab_names(&ui).contains(&name).then_some(name)
    }

    /// `name`'s tab is selected without its session shown.
    pub fn choose(&self, name: &str) {
        *self.chosen.borrow_mut() = Some(name.to_owned());
    }

    /// Another machine is shown: its tab is the selected one now.
    pub fn unchoose(&self) {
        self.chosen.borrow_mut().take();
    }

    fn saved(&self, name: &str) -> Option<Settings> {
        let ui = self.ui.upgrade()?;
        let config = Config::load(&ui.config_path);
        match ui.detached_display {
            Some(index) => config
                .rustdesk_monitors
                .get(name)?
                .get(&index.to_string())
                .cloned(),
            None => config.monitors.get(name).cloned(),
        }
    }

    /// Whether `name`'s screen is in use.
    pub fn owns(&self, name: &str) -> bool {
        self.running
            .borrow()
            .as_ref()
            .is_some_and(|(n, _)| n == name)
    }

    fn note(&self, message: &str) {
        *self.message.borrow_mut() = message.into();
        if let Some(ui) = self.ui.upgrade() {
            crate::show_status(&ui, message);
        }
    }

    /// Whether `name` is driven from this computer's edge.
    pub fn drives(&self, name: &str) -> bool {
        self.driven.borrow().contains_key(name)
    }

    /// Whether a driven `name` answers.
    pub fn drives_connected(&self, name: &str) -> bool {
        self.driven.borrow().get(name).is_some_and(|d| d.connected)
    }

    /// What the window says while `name`'s tab is selected and it is driven.
    pub fn control_status(&self, name: &str) -> String {
        match self.driven.borrow().get(name) {
            Some(d) if d.connected => format!(
                "Push the pointer past the {} edge to control {name}. Cross back, or \
                 press the release hotkey, to return.",
                d.side
            ),
            Some(_) => format!("Connecting to {name}…"),
            None => String::new(),
        }
    }

    /// What runs with no use for the window: machines driven, a screen in
    /// use. Empty when nothing does.
    fn background(&self) -> Vec<String> {
        let mut what: Vec<String> = self
            .driven
            .borrow()
            .keys()
            .map(|n| format!("controlling {n}"))
            .collect();
        if let Some((name, _)) = self.running.borrow().as_ref() {
            what.push(format!("using {name}'s screen"));
        }
        what
    }

    /// Hide the window in the tray while something runs in the background.
    /// Without a tray to bring it back from, the window stays.
    fn hide_window(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let what = self.background();
        if what.is_empty() || self.tray.borrow().is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let tooltip = format!("Gliff is {}. Click to show it.", what.join(", "));
        match Tray::show(tooltip, tx) {
            Ok(tray) => *self.tray.borrow_mut() = Some(tray),
            Err(e) => {
                self.note(&format!(
                    "Cannot hide the window: there is no tray in the bar to bring it back \
                     from ({e})."
                ));
                return;
            }
        }
        ui.window.set_visible(false);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(150), move || {
            let Some(c) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if c.tray.borrow().is_none() {
                return glib::ControlFlow::Break;
            }
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                // A click, or the icon gone with its thread: without the
                // icon, the window is the only way to stop what runs.
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => {
                    c.show_window();
                    glib::ControlFlow::Break
                }
            }
        });
    }

    /// Bring a hidden window back and take its tray icon away.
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

    /// The SSH target of a connected viewer session for `name`, if any.
    fn viewer_ssh_target(&self, name: &str) -> Option<gliff_transport::SshTarget> {
        let ui = self.ui.upgrade()?;
        let session = crate::find_session(&ui, name)?;
        if !session.connected.get() {
            return None;
        }
        match &session.endpoint {
            crate::net::Endpoint::Ssh(target) => Some(target.clone()),
            _ => None,
        }
    }

    fn hide_audio_popover(&self) {
        let popover = self.audio_popover.borrow_mut().take();
        if let Some(popover) = popover {
            popover.popdown();
            glib::idle_add_local_once(move || {
                if popover.parent().is_some() {
                    popover.unparent();
                }
            });
        }
    }

    /// Query remote output devices off the UI thread. If the remote has one
    /// output (or does not support listing), start listening immediately;
    /// otherwise open a popover selector on `sound_button`.
    fn activate_viewer_audio(self: &Rc<Self>, name: &str, target: &gliff_transport::SshTarget) {
        if self.listening.borrow().contains_key(name) {
            return;
        }
        self.hide_audio_popover();
        let gen = self.audio_query_gen.get() + 1;
        self.audio_query_gen.set(gen);

        // Keep the toggle un-depressed until listening actually starts (or the
        // user chooses a device from the popover).
        self.syncing.set(true);
        self.sound_button.set_active(false);
        self.syncing.set(false);
        self.sound_button.set_sensitive(false);

        let target_clone = target.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(sound::list_devices(&target_clone));
        });

        let weak = Rc::downgrade(self);
        let tab_name = name.to_string();
        let target_for_ui = target.clone();
        glib::timeout_add_local(Duration::from_millis(25), move || {
            let Some(c) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if c.audio_query_gen.get() != gen {
                c.sound_button.set_sensitive(true);
                return glib::ControlFlow::Break;
            }
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Ok(devices) => {
                    c.sound_button.set_sensitive(true);
                    if c.selected().as_deref() != Some(tab_name.as_str())
                        || c.drives(&tab_name)
                        || c.viewer_ssh_target(&tab_name).is_none()
                    {
                        return glib::ControlFlow::Break;
                    }
                    if devices.len() <= 1 {
                        let chosen = devices.into_iter().next();
                        c.start_listening(&tab_name, &target_for_ui, chosen);
                    } else {
                        c.show_audio_device_picker(&tab_name, &target_for_ui, devices);
                    }
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    c.sound_button.set_sensitive(true);
                    c.start_listening(&tab_name, &target_for_ui, None);
                    glib::ControlFlow::Break
                }
            }
        });
    }

    fn show_audio_device_picker(
        self: &Rc<Self>,
        name: &str,
        target: &gliff_transport::SshTarget,
        devices: Vec<AudioDevice>,
    ) {
        self.hide_audio_popover();

        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        list.set_margin_top(6);
        list.set_margin_bottom(6);
        list.set_margin_start(6);
        list.set_margin_end(6);

        let title = gtk::Label::new(Some("Listen to audio output"));
        title.set_xalign(0.0);
        title.add_css_class("dim-label");
        title.add_css_class("caption");
        title.set_margin_start(8);
        title.set_margin_end(8);
        title.set_margin_top(2);
        title.set_margin_bottom(4);
        list.append(&title);

        let popover = gtk::Popover::new();
        popover.set_autohide(true);
        popover.set_has_arrow(true);
        popover.set_child(Some(&list));
        popover.set_parent(&self.sound_button);

        for dev in devices {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let icon = gtk::Image::from_icon_name(if dev.default {
                "audio-volume-high-symbolic"
            } else {
                "audio-speakers-symbolic"
            });
            row.append(&icon);

            let label = gtk::Label::new(Some(&dev.name));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            label.set_max_width_chars(38);
            row.append(&label);

            if dev.default {
                let tag = gtk::Label::new(Some("Default"));
                tag.add_css_class("dim-label");
                tag.add_css_class("caption");
                row.append(&tag);
            }

            let btn = gtk::Button::builder()
                .child(&row)
                .css_classes(["flat"])
                .build();

            let weak = Rc::downgrade(self);
            let tab_name = name.to_string();
            let target_clone = target.clone();
            btn.connect_clicked(move |_| {
                if let Some(c) = weak.upgrade() {
                    c.hide_audio_popover();
                    c.start_listening(&tab_name, &target_clone, Some(dev.clone()));
                }
            });
            list.append(&btn);
        }

        let weak = Rc::downgrade(self);
        popover.connect_closed(move |p| {
            let pop = weak.upgrade().and_then(|c| {
                let mut slot = c.audio_popover.borrow_mut();
                if slot.as_ref().is_some_and(|cur| cur == p) {
                    slot.take()
                } else {
                    None
                }
            });
            if let Some(pop) = pop {
                glib::idle_add_local_once(move || {
                    if pop.parent().is_some() {
                        pop.unparent();
                    }
                });
            }
        });

        *self.audio_popover.borrow_mut() = Some(popover.clone());
        popover.popup();
    }

    /// Listen to a viewed SSH session's audio here without muting the remote.
    fn start_listening(
        self: &Rc<Self>,
        name: &str,
        target: &gliff_transport::SshTarget,
        device: Option<AudioDevice>,
    ) {
        if self.listening.borrow().contains_key(name) {
            return;
        }
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        let weak = Rc::downgrade(self);
        let ended_name = name.to_string();
        let (device_id, device_name) = match device {
            Some(d) => (Some(d.id), Some(d.name)),
            None => (None, None),
        };
        let started = Sound::listen(target, device_id.as_deref(), move |why| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            let matches = c
                .listening
                .borrow()
                .get(&ended_name)
                .is_some_and(|s| s.id == id);
            if !matches {
                return;
            }
            c.listening.borrow_mut().remove(&ended_name);
            if let Some(why) = why {
                c.note(&format!("No audio from {ended_name}: {why}"));
            }
            c.update_control_button();
        });
        match started {
            Ok(sound) => {
                self.listening.borrow_mut().insert(
                    name.to_string(),
                    ListeningStream {
                        id,
                        device_name,
                        sound,
                    },
                );
            }
            Err(e) => self.note(&format!("Cannot listen to {name}'s audio: {e}")),
        }
        self.update_control_button();
    }

    /// Stop listening to `name`'s viewer audio, if active.
    pub fn stop_listening(&self, name: &str) {
        let stream = self.listening.borrow_mut().remove(name);
        if let Some(stream) = stream {
            stream.sound.borrow_mut().take();
            self.update_control_button();
        }
    }

    fn stop_all_listening(&self) {
        let streams: Vec<_> = std::mem::take(&mut *self.listening.borrow_mut())
            .into_values()
            .collect();
        for stream in streams {
            stream.sound.borrow_mut().take();
        }
    }

    /// Play `name`'s sound here while it is driven.
    fn start_sound(self: &Rc<Self>, name: &str) {
        let playing = self.driven.borrow().get(name).map(|d| d.sound.is_some());
        if playing != Some(false) {
            return;
        }
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        let weak = Rc::downgrade(self);
        let ended_name = name.to_string();
        let started = Sound::start(name, move |why| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            // A sound stopped and started again ends after the new one
            // began; that end is not the new one's.
            match c.driven.borrow_mut().get_mut(&ended_name) {
                Some(d) if d.sound.as_ref().is_some_and(|(run, _)| *run == id) => d.sound = None,
                _ => return,
            }
            if let Some(why) = why {
                c.note(&format!("No sound from {ended_name}: {why}"));
            }
            c.update_control_button();
        });
        match started {
            Ok(sound) => {
                if let Some(d) = self.driven.borrow_mut().get_mut(name) {
                    d.sound = Some((id, sound));
                }
            }
            Err(e) => self.note(&format!("Cannot play {name}'s sound here: {e}")),
        }
        self.update_control_button();
    }

    fn stop_sound(&self, name: &str) {
        let sound = self
            .driven
            .borrow_mut()
            .get_mut(name)
            .and_then(|d| d.sound.take());
        if let Some((_, sound)) = sound {
            sound.borrow_mut().take();
        }
        self.update_control_button();
    }

    /// Keep whether `name`'s sound plays here for the next time.
    fn remember_sound(&self, name: &str, on: bool) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let saved = Config::update(&ui.config_path, |c| {
            if let Some(settings) = c.monitors.get_mut(name) {
                settings.sound = on;
            }
        });
        if let Err(e) = saved {
            self.note(&format!("Cannot save the sound setting: {e}"));
        }
    }

    /// Set the control button for the selected machine.
    pub fn update_control_button(&self) {
        let background = !self.background().is_empty();
        self.hide_button.set_visible(background);
        // Nothing left to run hidden: show what ended.
        if !background {
            self.show_window();
        }
        let selected = self.selected();
        let driving = selected.as_deref().is_some_and(|n| self.drives(n));
        let foreign = selected
            .as_deref()
            .is_some_and(|n| gliff_foreign::Target::parse(n).is_some());
        let viewing_ssh = !driving
            && !foreign
            && selected
                .as_deref()
                .is_some_and(|n| self.viewer_ssh_target(n).is_some());
        let playing = if driving {
            selected
                .as_deref()
                .and_then(|n| self.driven.borrow().get(n).map(|d| d.sound.is_some()))
                .unwrap_or(false)
        } else if viewing_ssh {
            selected
                .as_deref()
                .is_some_and(|n| self.listening.borrow().contains_key(n))
        } else {
            false
        };
        self.syncing.set(true);
        self.sound_button
            .set_visible((driving && !foreign) || viewing_ssh);
        self.sound_button.set_active(playing);
        self.syncing.set(false);
        self.sound_button.set_icon_name(if playing {
            "audio-volume-high-symbolic"
        } else {
            "audio-volume-muted-symbolic"
        });
        if let Some(name) = &selected {
            self.sound_button.set_tooltip_text(Some(&if driving {
                if playing {
                    format!("{name}'s sound plays here. Click to play it there again.")
                } else {
                    format!("Play {name}'s sound here instead of on its own speakers")
                }
            } else if playing {
                let dev = self
                    .listening
                    .borrow()
                    .get(name.as_str())
                    .and_then(|s| s.device_name.clone());
                match dev {
                    Some(dev) => format!("Listening to {name} ({dev}). Click to stop."),
                    None => format!("Listening to {name}'s audio here. Click to stop."),
                }
            } else {
                format!("Listen to {name}'s audio here (without muting {name})")
            }));
        }
        self.control_button.set_icon_name(if driving {
            crate::STOP_ICON
        } else {
            "input-mouse-symbolic"
        });
        self.control_button
            .set_tooltip_text(Some(&match (&selected, driving) {
                (Some(name), true) => format!("Stop controlling {name}"),
                (Some(name), false) => {
                    format!("Control {name} with this mouse and keyboard, across a screen edge")
                }
                (None, _) => "Control the selected machine with this mouse and keyboard".into(),
            }));
    }

    fn refresh(&self) {
        let running = self.running.borrow().is_some();
        self.button.set_icon_name(if running {
            crate::STOP_ICON
        } else {
            "video-display-symbolic"
        });
        self.button.set_tooltip_text(Some(if running {
            "Stop using the other machine's screen"
        } else {
            "Use the selected machine's screen as one more screen"
        }));
        self.settings_button.set_sensitive(!running);
        if let Some(ui) = self.ui.upgrade() {
            crate::refresh_tabs(&ui);
        }
        self.update_control_button();
    }

    /// Ask where `name`'s screen stands, then do what `then` says.
    fn configure(self: &Rc<Self>, name: String, then: Then) {
        if self.running.borrow().is_some() && then != Then::Control {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let detached = ui.detached_display;
        let saved = self.saved(&name).unwrap_or_else(|| {
            let mut settings = Settings::default();
            if let Some(index) = detached {
                if let Some(Ok(target)) = gliff_foreign::Target::parse(&name) {
                    settings.receiver = target.host;
                }
                if let Some(session) = crate::find_session(&ui, &name) {
                    if let Some(output) = session
                        .rustdesk_displays
                        .borrow()
                        .name(index)
                        .filter(|name| valid_output(name))
                    {
                        settings.output = output.to_owned();
                    }
                }
            }
            settings
        });
        let (title, body) = match then {
            Then::Control => (
                "Control with this mouse",
                format!(
                    "Where is {name}'s screen relative to this computer's? Push the \
                     pointer past that edge to move onto {name}; your keyboard follows it."
                ),
            ),
            _ => (
                "Use as a screen",
                format!(
                    "Where is {name}'s screen relative to this computer's? Your apps keep \
                     running here; {name} shows them and its keyboard and mouse control them."
                ),
            ),
        };
        let dialog = adw::AlertDialog::new(Some(title), Some(&body));
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        let grid = gtk::Grid::builder()
            .row_spacing(6)
            .column_spacing(6)
            .halign(gtk::Align::Center)
            .build();
        grid.attach(&gtk::Label::new(Some("This computer")), 1, 1, 1, 1);
        let mut sides: Vec<(&'static str, gtk::ToggleButton)> = Vec::new();
        for (side, label, x, y) in SIDES {
            let b = gtk::ToggleButton::with_label(label);
            if let Some((_, first)) = sides.first() {
                b.set_group(Some(first));
            }
            b.set_active(saved.side == side);
            grid.attach(&b, x, y, 1, 1);
            sides.push((side, b));
        }
        content.append(&grid);
        let labels: Vec<&str> = ALIGNMENTS.iter().map(|(_, l)| *l).collect();
        let align = gtk::DropDown::from_strings(&labels);
        align.set_selected(
            ALIGNMENTS
                .iter()
                .position(|(a, _)| *a == saved.alignment)
                .unwrap_or(0) as u32,
        );
        // Only a screen in use lines up along the side; the pointer crosses
        // anywhere along it.
        align.set_visible(then != Then::Control);
        content.append(&align);
        let receiver = detached.map(|index| {
            let explanation = gtk::Label::new(Some(&format!(
                "To use monitor {} as an extension, connect to a compatible Gliff receiver over SSH.",
                i64::from(index) + 1
            )));
            explanation.set_wrap(true);
            explanation.set_xalign(0.0);
            content.append(&explanation);
            let ssh = adw::EntryRow::builder()
                .title("SSH address (user@host)")
                .text(&saved.receiver)
                .build();
            let output = adw::EntryRow::builder()
                .title("Display connector (e.g. DP-1)")
                .text(&saved.output)
                .build();
            let fields = gtk::ListBox::builder()
                .css_classes(["boxed-list"])
                .selection_mode(gtk::SelectionMode::None)
                .build();
            fields.append(&ssh);
            fields.append(&output);
            content.append(&fields);
            (ssh, output)
        });
        dialog.set_extra_child(Some(&content));
        dialog.add_responses(&[
            ("cancel", "Cancel"),
            (
                "save",
                match then {
                    Then::Nothing => "Save",
                    Then::UseScreen => "Save and Use",
                    Then::Control => "Save and Control",
                },
            ),
        ]);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");
        let c = self.clone();
        glib::spawn_future_local(async move {
            if dialog.choose_future(Some(&ui.window)).await != "save" || c.closing.get() {
                return;
            }
            let settings = Settings {
                side: sides
                    .iter()
                    .find(|(_, b)| b.is_active())
                    .map_or("right", |(s, _)| *s)
                    .into(),
                alignment: ALIGNMENTS[(align.selected() as usize).min(2)].0.into(),
                sound: saved.sound,
                receiver: receiver
                    .as_ref()
                    .map_or_else(String::new, |(ssh, _)| ssh.text().trim().to_owned()),
                output: receiver
                    .as_ref()
                    .map_or_else(String::new, |(_, output)| output.text().trim().to_owned()),
            };
            if detached.is_some()
                && (then == Then::UseScreen && !settings.has_receiver()
                    || !settings.receiver.is_empty() && !valid_receiver(&settings.receiver)
                    || !settings.output.is_empty() && !valid_output(&settings.output))
            {
                c.note("Enter a valid SSH address and display connector to use this screen.");
                return;
            }
            let saved = Config::update(&ui.config_path, |c| {
                if let Some(index) = detached {
                    c.rustdesk_monitors
                        .entry(name.clone())
                        .or_default()
                        .insert(index.to_string(), settings.clone());
                } else {
                    c.monitors.insert(name.clone(), settings.clone());
                }
            });
            if let Err(e) = saved {
                c.note(&format!("Cannot save the screen settings: {e}"));
                return;
            }
            match then {
                Then::Nothing => {}
                Then::UseScreen => c.start(name, &settings),
                Then::Control => c.start_control(name, &settings),
            }
        });
    }

    fn start(self: &Rc<Self>, name: String, settings: &Settings) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if self.closing.get() || self.running.borrow().is_some() {
            return;
        }
        if ui.windows.screen_in_use.get() {
            self.note("Stop using the screen in the other Gliff window first.");
            return;
        }
        if self.drives(&name) {
            self.note(&format!("Stop controlling {name} first."));
            return;
        }
        // Showing that machine here while it shows this screen would put
        // the screen inside itself. Its tab stays selected, not the next one.
        let detached = if ui.detached_display.is_some() {
            if !settings.has_receiver() {
                return;
            }
            let Some(session) = crate::find_session(&ui, &name) else {
                return;
            };
            Some(session)
        } else {
            crate::show_lending(&ui, &name);
            None
        };
        let target = Target {
            host: if detached.is_some() {
                settings.receiver.clone()
            } else {
                name.clone()
            },
            remote_bin: ui.cli.remote_gliff.clone(),
            output: detached.as_ref().map(|_| settings.output.clone()),
        };
        let weak = Rc::downgrade(self);
        let windows = ui.windows.clone();
        let ended_name = name.clone();
        let started = Display::start(&target, &settings.side, &settings.alignment, move |why| {
            windows.screen_in_use.set(false);
            let Some(c) = weak.upgrade() else {
                return;
            };
            if c.owns(&ended_name) {
                c.running.borrow_mut().take();
            }
            if c.closing.get() {
                return;
            }
            if let Some(ui) = c.ui.upgrade().filter(|ui| ui.detached_display.is_some()) {
                if let Some(session) = crate::find_session(&ui, &ended_name) {
                    session.retries.set(0);
                    session.gave_up.set(false);
                    crate::start_session(ui.clone(), session.clone());
                    crate::show_session(&ui, &session);
                }
            }
            c.note(&match why {
                Some(why) => format!("{ended_name}'s screen stopped: {why}"),
                None => format!("Stopped using {ended_name}'s screen."),
            });
            c.refresh();
        });
        match started {
            Ok(display) => {
                ui.windows.screen_in_use.set(true);
                if let Some(session) = detached {
                    self.choose(&name);
                    crate::pause_detached_view(&ui, &session);
                }
                *self.running.borrow_mut() = Some((name.clone(), display));
                self.note(&format!("Using {name}'s screen. Stop gives it back."));
            }
            Err(e) => self.note(&format!("Cannot use {name}'s screen: {e}")),
        }
        self.refresh();
    }

    /// Drive `name` from the edge on `settings.side`, until stopped.
    /// Why `name` cannot be driven with `settings` now, already shown.
    fn control_refused(&self, name: &str, settings: &Settings) -> bool {
        if self.owns(name) {
            self.note(&format!(
                "{name}'s screen is in use as a screen of this computer. Stop that first."
            ));
            return true;
        }
        let taken = self
            .driven
            .borrow()
            .iter()
            .find(|(_, d)| d.side == settings.side)
            .map(|(n, _)| n.clone());
        if let Some(other) = taken {
            self.note(&format!(
                "{other} is already on the {} side. Stop controlling it, or place {name} \
                 on another side.",
                settings.side
            ));
            return true;
        }
        false
    }

    /// Drive `name`, once its gliff-server can be, offering to update it
    /// when it is too old: left to fail, it would only retry for ever.
    fn start_control(self: &Rc<Self>, name: String, settings: &Settings) {
        self.stop_listening(&name);
        self.start_control_after(name, settings, None);
    }

    /// [`start_control`](Self::start_control); `refused` says why the last
    /// login to an RDP or RustDesk machine was turned down.
    fn start_control_after(
        self: &Rc<Self>,
        name: String,
        settings: &Settings,
        refused: Option<String>,
    ) {
        if self.closing.get()
            || self.control_refused(&name, settings)
            || self.checking.borrow().contains_key(&name)
        {
            return;
        }
        let attempt = self.next_id.get() + 1;
        self.next_id.set(attempt);
        self.checking.borrow_mut().insert(name.clone(), attempt);
        if let Some(target) = gliff_foreign::Target::parse(&name) {
            let target = match target {
                Ok(target) => target,
                Err(why) => {
                    self.checking.borrow_mut().remove(&name);
                    self.note(&format!("Cannot control {name}: {why}"));
                    return;
                }
            };
            let settings = settings.clone();
            let c = self.clone();
            glib::spawn_future_local(async move {
                let Some(ui) = c.ui.upgrade() else {
                    return;
                };
                let login =
                    crate::foreign_ui::credentials(&ui.window, &name, &target, refused.as_deref())
                        .await;
                if !c.finish_check(&name, attempt) {
                    return;
                }
                let Some(login) = login else {
                    c.note(&format!("Not logged in to {name}."));
                    return;
                };
                if c.control_refused(&name, &settings) {
                    return;
                }
                let known_certificate = Config::load(&ui.config_path)
                    .certificates
                    .get(&name)
                    .cloned();
                let remember = login.remember.then(|| login.credentials.clone());
                let foreign = control::Foreign {
                    target,
                    credentials: Some(login.credentials),
                    known_certificate,
                };
                c.drive(
                    name.clone(),
                    &settings,
                    ui.cli.server_bin.clone(),
                    Some(foreign),
                );
                if let Some(d) = c.driven.borrow_mut().get_mut(&name) {
                    d.remember_login = remember;
                }
            });
            return;
        }
        self.note(&format!("Checking {name}…"));
        let settings = settings.clone();
        let c = self.clone();
        glib::spawn_future_local(async move {
            let server_bin = c.server_for(&name, attempt).await;
            if !c.finish_check(&name, attempt) {
                return;
            }
            if let Some(server_bin) = server_bin {
                if !c.control_refused(&name, &settings) {
                    c.drive(name, &settings, server_bin, None);
                }
            }
        });
    }

    /// The gliff-server to drive `name` with, after updating it if the user
    /// agrees; `None` when it cannot be driven. A machine that does not
    /// answer counts: connecting says why it failed.
    async fn server_for(&self, name: &str, attempt: u64) -> Option<String> {
        let ui = self.ui.upgrade()?;
        let server_bin = ui.cli.server_bin.clone();
        if let Some(found) = self.server_that_controls(name, &server_bin).await {
            return Some(found);
        }
        if !self.check_is_current(name, attempt) {
            return None;
        }
        let confirmed = remote_install::confirm_update(&ui.window, name).await;
        if !self.check_is_current(name, attempt) {
            return None;
        }
        if !confirmed {
            self.note(&format!(
                "{name} needs a newer gliff-server to be controlled."
            ));
            return None;
        }
        self.note(&format!("Installing gliff-server on {name}…"));
        match remote_install::update_server(name).await {
            Outcome::Ready(_) | Outcome::Shadowed(_) => {}
            Outcome::Failed(why) => {
                self.note(&format!("Could not install gliff-server: {why}"));
                return None;
            }
        }
        if let Some(found) = self.server_that_controls(name, &server_bin).await {
            return Some(found);
        }
        self.note(&format!(
            "{name} still runs an older gliff-server, which comes first on its PATH \
             over ssh."
        ));
        None
    }

    /// `server_bin` when it can control `name`, or did not say; else the
    /// one gliff installs for the user there, when that one can, as an
    /// older package first on that machine's PATH would hide it.
    async fn server_that_controls(&self, name: &str, server_bin: &str) -> Option<String> {
        if remote_install::supports_control(name, server_bin).await != Some(false) {
            return Some(server_bin.to_string());
        }
        let user_server = remote_install::USER_SERVER;
        if remote_install::supports_control(name, user_server).await == Some(true) {
            tracing::info!(machine = %name, server = user_server, "driving with the user install");
            return Some(user_server.to_string());
        }
        None
    }

    fn drive(
        self: &Rc<Self>,
        name: String,
        settings: &Settings,
        server_bin: String,
        foreign: Option<control::Foreign>,
    ) {
        if self.closing.get() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let Some(side) = hypr_edge::Side::parse(&settings.side) else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let handle = control::Handle::spawn(
            vec![control::Control {
                side,
                host: name.clone(),
                foreign: foreign.clone(),
            }],
            server_bin,
            ui.cli.release_hotkey.clone(),
            !ui.cli.no_clipboard,
            tx,
        );
        let handle = match handle {
            Ok(handle) => handle,
            Err(e) => {
                self.note(&format!("Cannot control {name}: {e}"));
                return;
            }
        };
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        self.driven.borrow_mut().insert(
            name.clone(),
            Driven {
                id,
                side: settings.side.clone(),
                handle,
                connected: false,
                sound: None,
                remember_login: None,
            },
        );
        // Sound comes over ssh from a gliff machine only.
        if settings.sound && foreign.is_none() {
            self.start_sound(&name);
        }
        // Showing that machine here as well would only take the pointer
        // away from its edge.
        crate::show_controlling(&ui, &name);
        self.refresh();
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(c) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            while let Ok(report) = rx.try_recv() {
                if !c.on_report(&name, id, report) {
                    return glib::ControlFlow::Break;
                }
            }
            glib::ControlFlow::Continue
        });
    }

    /// Act on a report from `name`'s control run `id`; false once that run
    /// is over.
    fn on_report(self: &Rc<Self>, name: &str, id: u64, report: Report) -> bool {
        let current = self.driven.borrow().get(name).is_some_and(|d| d.id == id);
        if !current {
            return !matches!(report, Report::Ended { .. });
        }
        let shown = self.chosen().as_deref() == Some(name);
        match report {
            Report::Connected { .. } => {
                let remember = self
                    .driven
                    .borrow_mut()
                    .get_mut(name)
                    .and_then(|d| d.remember_login.take());
                if let Some(c) = remember {
                    crate::foreign_ui::remember(name, &c);
                }
                self.set_connected(name, true);
                if shown {
                    self.note(&self.control_status(name));
                }
            }
            Report::Disconnected { error, .. } => {
                self.set_connected(name, false);
                if shown {
                    self.note(&match error {
                        Some(e) => format!("Cannot reach {name}: {e}. Trying again…"),
                        None => format!("{name} went away. Trying again…"),
                    });
                }
            }
            Report::LoginRefused { error, .. } => {
                self.stop_control(name);
                if let Some(settings) = self.saved(name).filter(Settings::valid) {
                    self.start_control_after(name.to_string(), &settings, Some(error));
                }
                return false;
            }
            Report::Ended { error } => {
                self.driven.borrow_mut().remove(name);
                self.note(&match error {
                    Some(e) => format!("Stopped controlling {name}: {e}"),
                    None => format!("Stopped controlling {name}."),
                });
                self.refresh();
                return false;
            }
        }
        true
    }

    fn set_connected(&self, name: &str, connected: bool) {
        if let Some(d) = self.driven.borrow_mut().get_mut(name) {
            d.connected = connected;
        }
        if let Some(ui) = self.ui.upgrade() {
            crate::refresh_tabs(&ui);
        }
    }

    fn check_is_current(&self, name: &str, attempt: u64) -> bool {
        !self.closing.get() && self.checking.borrow().get(name) == Some(&attempt)
    }

    fn finish_check(&self, name: &str, attempt: u64) -> bool {
        if !self.check_is_current(name, attempt) {
            return false;
        }
        self.cancel_check(name);
        true
    }

    pub fn cancel_check(&self, name: &str) {
        self.checking.borrow_mut().remove(name);
    }

    /// Stop driving `name`. Its thread gives the pointer back and is joined
    /// off the main loop.
    pub fn stop_control(&self, name: &str) {
        self.cancel_check(name);
        let Some(mut driven) = self.driven.borrow_mut().remove(name) else {
            return;
        };
        driven.handle.stop();
        if let Some((_, sound)) = driven.sound.take() {
            sound.borrow_mut().take();
        }
        let handle = driven.handle;
        std::thread::spawn(move || drop(handle));
        self.note(&format!("Stopped controlling {name}."));
        self.refresh();
    }

    pub fn stop(&self) {
        if let Some((_, display)) = self.running.borrow().as_ref() {
            if let Some(d) = display.borrow_mut().as_mut() {
                d.stop();
            }
        }
    }
}
