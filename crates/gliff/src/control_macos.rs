//! Native macOS edge-control driver (`CGEventTap` + Gliff `--control` over SSH).
//!
//! Pushes this Mac's pointer and keyboard onto a remote machine sitting on
//! `left`, `right`, `above`, or `below` of this Mac's desktop. Moving the
//! pointer past that edge detaches the local cursor, forwards mouse/keyboard
//! events over SSH to `gliff-server --stdio --control <opposite_side>`, and
//! returns seamlessly when crossing back or pressing `Shift+Esc`.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use gliff_proto::{Axis, ClientCaps, ClientMsg, Codec, ServerMsg, PROTOCOL_VERSION};
use gliff_transport::{spawn_ssh, Framed, SshStream, SshTarget};
use gtk4::gdk::Key;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(20);
const STABLE: Duration = Duration::from_secs(10);
const KEEPALIVE: Duration = Duration::from_secs(2);
const SILENCE: Duration = Duration::from_secs(6);
const SETTLE: Duration = Duration::from_millis(350);
const RELEASE_INSET: f64 = 10.0;

// Linux evdev mouse button codes expected by gliff-server.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Above,
    Below,
}

impl Side {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "above" => Some(Self::Above),
            "below" => Some(Self::Below),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Above => "above",
            Self::Below => "below",
        }
    }

    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Above => Self::Below,
            Self::Below => Self::Above,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    Connected,
    Disconnected { error: Option<String> },
    Ended { error: Option<String> },
}

pub struct Handle {
    stop: Option<oneshot::Sender<()>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Handle {
    pub fn spawn(
        side: Side,
        host: String,
        server_bin: String,
        keymap: crate::keymap::Keymap,
        report: std_mpsc::Sender<Report>,
    ) -> std::io::Result<Self> {
        let (stop, stopped) = oneshot::channel::<()>();
        let join = std::thread::Builder::new()
            .name("gliff-control-macos".into())
            .spawn(move || {
                let tell = report.clone();
                let res = run_control_loop(side, host, server_bin, keymap, stopped, move |r| {
                    let _ = tell.send(r);
                });
                let _ = report.send(Report::Ended {
                    error: res.err().map(|e| format!("{e:#}")),
                });
            })?;
        Ok(Self {
            stop: Some(stop),
            join: Some(join),
        })
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

// ---------------------------------------------------------------------------
// CoreGraphics / CoreFoundation / ApplicationServices FFI
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

type CFMachPortRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CGEventTapProxy = *mut c_void;
type CGEventRef = *mut c_void;
type CFStringRef = *const c_void;
type CFDictionaryRef = *const c_void;

type CGEventTapCallBack =
    unsafe extern "C" fn(CGEventTapProxy, u32, CGEventRef, *mut c_void) -> CGEventRef;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

const K_CG_EVENT_NULL: u32 = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS1: u32 = 11;
const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS2: u32 = 12;
const K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS: u32 = 88;
const K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS1: u32 = 96;
const K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS2: u32 = 97;

const K_CG_FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;
const K_CG_FLAG_SHIFT: u64 = 0x0002_0000;
const K_CG_FLAG_CONTROL: u64 = 0x0004_0000;
const K_CG_FLAG_ALTERNATE: u64 = 0x0008_0000;
const K_CG_FLAG_COMMAND: u64 = 0x0010_0000;

extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    static kCFBooleanTrue: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;

    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;

    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;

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
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetDoubleValueField(event: CGEventRef, field: u32) -> f64;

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

    fn gliff_enable_background_cursor();
    fn gliff_cursor_hide();
    fn gliff_cursor_show();
    fn gliff_begin_latency_critical_activity() -> *mut c_void;
    fn gliff_end_latency_critical_activity(token: *mut c_void);
}

fn check_accessibility(prompt: bool) -> bool {
    // SAFETY: Standard ApplicationServices Accessibility TCC check.
    unsafe {
        if AXIsProcessTrusted() {
            return true;
        }
        if !prompt {
            return false;
        }
        let keys = [kAXTrustedCheckOptionPrompt];
        let vals = [kCFBooleanTrue];
        let dict = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            std::ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
            std::ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
        );
        let trusted = AXIsProcessTrustedWithOptions(dict);
        if !dict.is_null() {
            CFRelease(dict);
        }
        trusted
    }
}

#[derive(Clone, Copy, Debug)]
struct DesktopBounds {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

fn local_desktop_bounds() -> DesktopBounds {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: Valid output array and count pointer.
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != 0 || count == 0 {
        return DesktopBounds {
            min_x: 0.0,
            min_y: 0.0,
            max_x: 1512.0,
            max_y: 982.0,
        };
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &did in &ids[..(count as usize).min(ids.len())] {
        // SAFETY: `did` was returned by `CGGetActiveDisplayList`.
        let r = unsafe { CGDisplayBounds(did) };
        min_x = min_x.min(r.origin.x);
        min_y = min_y.min(r.origin.y);
        max_x = max_x.max(r.origin.x + r.size.width);
        max_y = max_y.max(r.origin.y + r.size.height);
    }
    DesktopBounds {
        min_x,
        min_y,
        max_x,
        max_y,
    }
}

struct TapShared {
    side: Side,
    out_tx: UnboundedSender<ClientMsg>,
    remote_extent: Mutex<Option<(f64, f64)>>,
    remote_active: AtomicBool,
}

struct TapState {
    shared: Arc<TapShared>,
    tap_port: CFMachPortRef,
    bounds: DesktopBounds,
    hold_pt: CGPoint,
    rx: f64,
    ry: f64,
    rw: f64,
    rh: f64,
    last_flags: u64,
    held_keys: BTreeSet<u32>,
    last_returned: Option<Instant>,
    entered_at: Option<Instant>,
    warped_at: Option<Instant>,
}

impl TapState {
    fn release_to_local(&mut self) {
        if !self.shared.remote_active.swap(false, Ordering::AcqRel) {
            return;
        }
        for code in std::mem::take(&mut self.held_keys) {
            let _ = self.shared.out_tx.send(ClientMsg::Key {
                keycode: code,
                pressed: false,
            });
        }
        let b = self.bounds;
        let along = match self.shared.side {
            Side::Left | Side::Right => (self.ry / self.rh.max(1.0)).clamp(0.0, 1.0),
            Side::Above | Side::Below => (self.rx / self.rw.max(1.0)).clamp(0.0, 1.0),
        };
        let pt = match self.shared.side {
            Side::Left => CGPoint {
                x: b.min_x + RELEASE_INSET,
                y: b.min_y + along * (b.max_y - b.min_y),
            },
            Side::Right => CGPoint {
                x: b.max_x - RELEASE_INSET,
                y: b.min_y + along * (b.max_y - b.min_y),
            },
            Side::Above => CGPoint {
                x: b.min_x + along * (b.max_x - b.min_x),
                y: b.min_y + RELEASE_INSET,
            },
            Side::Below => CGPoint {
                x: b.min_x + along * (b.max_x - b.min_x),
                y: b.max_y - RELEASE_INSET,
            },
        };
        // SAFETY: Warps cursor cleanly inside the crossing edge and restores
        // visibility on the AppKit main queue.
        unsafe {
            CGWarpMouseCursorPosition(pt);
            gliff_cursor_show();
        }
        self.last_returned = Some(Instant::now());
    }

    fn enter_remote(&mut self, loc: CGPoint, rw: f64, rh: f64) {
        self.bounds = local_desktop_bounds();
        let b = self.bounds;
        self.hold_pt = CGPoint {
            x: (b.min_x + b.max_x) * 0.5,
            y: (b.min_y + b.max_y) * 0.5,
        };
        self.rw = rw.max(1.0);
        self.rh = rh.max(1.0);
        match self.shared.side {
            Side::Right => {
                let frac = ((loc.y - b.min_y) / (b.max_y - b.min_y).max(1.0)).clamp(0.0, 1.0);
                self.rx = 4.0;
                self.ry = frac * self.rh;
            }
            Side::Left => {
                let frac = ((loc.y - b.min_y) / (b.max_y - b.min_y).max(1.0)).clamp(0.0, 1.0);
                self.rx = (self.rw - 4.0).max(0.0);
                self.ry = frac * self.rh;
            }
            Side::Below => {
                let frac = ((loc.x - b.min_x) / (b.max_x - b.min_x).max(1.0)).clamp(0.0, 1.0);
                self.rx = frac * self.rw;
                self.ry = 4.0;
            }
            Side::Above => {
                let frac = ((loc.x - b.min_x) / (b.max_x - b.min_x).max(1.0)).clamp(0.0, 1.0);
                self.rx = frac * self.rw;
                self.ry = (self.rh - 4.0).max(0.0);
            }
        }
        self.shared.remote_active.store(true, Ordering::Release);
        self.entered_at = Some(Instant::now());
        // SAFETY: Hide cursor on the AppKit main queue (with SetsCursorInBackground)
        // and warp the hidden cursor to the center of the desktop so macOS never
        // clamps mouse deltas against a display border even when unfocused.
        unsafe {
            gliff_cursor_hide();
            CGWarpMouseCursorPosition(self.hold_pt);
        }
        let _ = self.shared.out_tx.send(ClientMsg::PointerMotion {
            x: self.rx,
            y: self.ry,
        });
    }
}

unsafe extern "C" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    ev_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    // SAFETY: `user_info` points to `TapState` owned by the tap thread for the
    // entire lifetime of `CFRunLoopRun`.
    let state = unsafe { &mut *(user_info as *mut TapState) };

    if ev_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT {
        if !state.tap_port.is_null() {
            // SAFETY: Re-enables our own live mach port tap after a transient timeout.
            unsafe { CGEventTapEnable(state.tap_port, true) };
        }
        return event;
    }
    if ev_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT {
        state.release_to_local();
        if !state.tap_port.is_null() {
            // SAFETY: Re-enables our own live mach port tap once secure input ends.
            unsafe { CGEventTapEnable(state.tap_port, true) };
        }
        return event;
    }

    let remote_extent = *state
        .shared
        .remote_extent
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some((rw, rh)) = remote_extent else {
        if state.shared.remote_active.load(Ordering::Acquire) {
            state.release_to_local();
        }
        return event;
    };

    if !state.shared.remote_active.load(Ordering::Acquire) {
        if ev_type == K_CG_EVENT_MOUSE_MOVED
            || ev_type == K_CG_EVENT_LEFT_MOUSE_DRAGGED
            || ev_type == K_CG_EVENT_RIGHT_MOUSE_DRAGGED
            || ev_type == K_CG_EVENT_OTHER_MOUSE_DRAGGED
        {
            if state.last_returned.is_some_and(|t| t.elapsed() < SETTLE) {
                return event;
            }
            // SAFETY: Valid `CGEventRef` delivered to our event tap callback.
            let (loc, dx, dy) = unsafe {
                (
                    CGEventGetLocation(event),
                    CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) as f64,
                    CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) as f64,
                )
            };
            let b = state.bounds;
            let hit = match state.shared.side {
                Side::Left => loc.x <= b.min_x + 1.0 || (dx < 0.0 && (loc.x + dx) <= b.min_x + 1.0),
                Side::Right => {
                    loc.x >= b.max_x - 2.0 || (dx > 0.0 && (loc.x + dx) >= b.max_x - 1.0)
                }
                Side::Above => {
                    loc.y <= b.min_y + 1.0 || (dy < 0.0 && (loc.y + dy) <= b.min_y + 1.0)
                }
                Side::Below => {
                    loc.y >= b.max_y - 2.0 || (dy > 0.0 && (loc.y + dy) >= b.max_y - 1.0)
                }
            };
            if hit {
                state.enter_remote(loc, rw, rh);
                // SAFETY: Valid `CGEventRef`; nullifying type ensures WindowServer drops it.
                unsafe { CGEventSetType(event, K_CG_EVENT_NULL) };
                return std::ptr::null_mut();
            }
        }
        return event;
    }

    // Active remote control mode: translate and swallow local events.
    match ev_type {
        K_CG_EVENT_MOUSE_MOVED
        | K_CG_EVENT_LEFT_MOUSE_DRAGGED
        | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
        | K_CG_EVENT_OTHER_MOUSE_DRAGGED => {
            // SAFETY: Valid `CGEventRef` delivered to our event tap callback.
            let (loc, dx, dy) = unsafe {
                (
                    CGEventGetLocation(event),
                    CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) as f64,
                    CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) as f64,
                )
            };

            // Filter bogus warp deltas (e.g. edge -> center jump after enter_remote,
            // same guard as Input Leap / Synergy's bogusZoneSize check).
            let b = state.bounds;
            let max_dx = ((b.max_x - b.min_x) * 0.35).max(250.0);
            let max_dy = ((b.max_y - b.min_y) * 0.35).max(250.0);
            let fresh_enter = state
                .entered_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(50));
            let fresh_warp = state
                .warped_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(25));
            let bogus = dx.abs() > max_dx
                || dy.abs() > max_dy
                || ((fresh_enter || fresh_warp) && (dx.abs() > 100.0 || dy.abs() > 100.0));

            if !bogus {
                state.rx += dx;
                state.ry += dy;

                let returned = match state.shared.side {
                    Side::Right => state.rx < 0.0,
                    Side::Left => state.rx > state.rw,
                    Side::Below => state.ry < 0.0,
                    Side::Above => state.ry > state.rh,
                };
                if returned {
                    state.release_to_local();
                    // SAFETY: Valid `CGEventRef`; nullifying type ensures WindowServer drops it.
                    unsafe { CGEventSetType(event, K_CG_EVENT_NULL) };
                    return std::ptr::null_mut();
                }

                state.rx = state.rx.clamp(0.0, state.rw);
                state.ry = state.ry.clamp(0.0, state.rh);
                let _ = state.shared.out_tx.send(ClientMsg::PointerMotion {
                    x: state.rx,
                    y: state.ry,
                });
            }

            // Re-center only if WindowServer let the hidden cursor drift near a
            // display border (or far from hold_pt), avoiding a WindowServer warp
            // IPC on every mouse motion event.
            let margin = 80.0;
            let near_border = loc.x < b.min_x + margin
                || loc.x > b.max_x - margin
                || loc.y < b.min_y + margin
                || loc.y > b.max_y - margin;
            let far_from_hold =
                (loc.x - state.hold_pt.x).abs() > 200.0 || (loc.y - state.hold_pt.y).abs() > 200.0;
            if near_border || far_from_hold {
                // SAFETY: Pins the hidden cursor at the center of the desktop.
                unsafe { CGWarpMouseCursorPosition(state.hold_pt) };
                state.warped_at = Some(Instant::now());
            }
        }
        K_CG_EVENT_LEFT_MOUSE_DOWN | K_CG_EVENT_LEFT_MOUSE_UP => {
            let _ = state.shared.out_tx.send(ClientMsg::PointerButton {
                button: BTN_LEFT,
                pressed: ev_type == K_CG_EVENT_LEFT_MOUSE_DOWN,
            });
        }
        K_CG_EVENT_RIGHT_MOUSE_DOWN | K_CG_EVENT_RIGHT_MOUSE_UP => {
            let _ = state.shared.out_tx.send(ClientMsg::PointerButton {
                button: BTN_RIGHT,
                pressed: ev_type == K_CG_EVENT_RIGHT_MOUSE_DOWN,
            });
        }
        K_CG_EVENT_OTHER_MOUSE_DOWN | K_CG_EVENT_OTHER_MOUSE_UP => {
            // SAFETY: Valid `CGEventRef`.
            let num = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER) };
            let btn = match num {
                2 => BTN_MIDDLE,
                3 => BTN_SIDE,
                4 => BTN_EXTRA,
                _ => BTN_MIDDLE,
            };
            let _ = state.shared.out_tx.send(ClientMsg::PointerButton {
                button: btn,
                pressed: ev_type == K_CG_EVENT_OTHER_MOUSE_DOWN,
            });
        }
        K_CG_EVENT_SCROLL_WHEEL => {
            // SAFETY: Valid `CGEventRef`.
            let continuous = unsafe {
                CGEventGetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS)
            } != 0;
            let (dy, dx) = if continuous {
                // SAFETY: Valid `CGEventRef` delivered to our event tap callback.
                let (py, px) = unsafe {
                    (
                        CGEventGetDoubleValueField(
                            event,
                            K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS1,
                        ),
                        CGEventGetDoubleValueField(
                            event,
                            K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS2,
                        ),
                    )
                };
                (-py, -px)
            } else {
                // SAFETY: Valid `CGEventRef` delivered to our event tap callback.
                let (ly, lx) = unsafe {
                    (
                        CGEventGetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS1),
                        CGEventGetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS2),
                    )
                };
                ((-ly as f64) * 15.0, (-lx as f64) * 15.0)
            };
            if dy.abs() > 0.01 {
                let _ = state.shared.out_tx.send(ClientMsg::PointerAxis {
                    axis: Axis::Vertical,
                    value: dy,
                    discrete: (!continuous).then(|| dy.signum() as i32),
                    stop: false,
                });
            }
            if dx.abs() > 0.01 {
                let _ = state.shared.out_tx.send(ClientMsg::PointerAxis {
                    axis: Axis::Horizontal,
                    value: dx,
                    discrete: (!continuous).then(|| dx.signum() as i32),
                    stop: false,
                });
            }
        }
        K_CG_EVENT_KEY_DOWN | K_CG_EVENT_KEY_UP => {
            // SAFETY: Valid `CGEventRef` delivered to our event tap callback.
            let (keycode, flags) = unsafe {
                (
                    CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u32,
                    CGEventGetFlags(event),
                )
            };
            let pressed = ev_type == K_CG_EVENT_KEY_DOWN;

            // Built-in Shift+Esc release hotkey returns control immediately.
            if pressed && keycode == 0x35 && (flags & K_CG_FLAG_SHIFT) != 0 {
                state.release_to_local();
                // SAFETY: Valid `CGEventRef`; nullifying type ensures WindowServer drops it.
                unsafe { CGEventSetType(event, K_CG_EVENT_NULL) };
                return std::ptr::null_mut();
            }

            if let Some(evdev) = crate::platform::macos_keycode_to_evdev(keycode, Key::VoidSymbol) {
                if pressed {
                    state.held_keys.insert(evdev);
                } else {
                    state.held_keys.remove(&evdev);
                }
                let _ = state.shared.out_tx.send(ClientMsg::Key {
                    keycode: evdev,
                    pressed,
                });
            }
        }
        K_CG_EVENT_FLAGS_CHANGED => {
            // SAFETY: Valid `CGEventRef` delivered to our event tap callback.
            let (flags, keycode) = unsafe {
                (
                    CGEventGetFlags(event),
                    CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u32,
                )
            };
            let changed = flags ^ state.last_flags;
            state.last_flags = flags;

            let mask_for_key = match keycode {
                0x38 | 0x3c => Some(K_CG_FLAG_SHIFT),
                0x3b | 0x3e => Some(K_CG_FLAG_CONTROL),
                0x3a | 0x3d => Some(K_CG_FLAG_ALTERNATE),
                0x37 | 0x36 => Some(K_CG_FLAG_COMMAND),
                0x39 => Some(K_CG_FLAG_ALPHA_SHIFT),
                _ => None,
            };
            if let Some(mask) = mask_for_key.filter(|&m| (changed & m) != 0) {
                let pressed = (flags & mask) != 0;
                if let Some(evdev) =
                    crate::platform::macos_keycode_to_evdev(keycode, Key::VoidSymbol)
                {
                    if pressed {
                        state.held_keys.insert(evdev);
                    } else {
                        state.held_keys.remove(&evdev);
                    }
                    let _ = state.shared.out_tx.send(ClientMsg::Key {
                        keycode: evdev,
                        pressed,
                    });
                }
            }
        }
        _ => {}
    }

    // SAFETY: Valid `CGEventRef`; nullifying type ensures WindowServer drops it.
    unsafe { CGEventSetType(event, K_CG_EVENT_NULL) };
    std::ptr::null_mut()
}

struct EventTapGuard {
    run_loop: Arc<Mutex<Option<usize>>>,
    activity_token: usize,
    join: Option<std::thread::JoinHandle<()>>,
}

impl EventTapGuard {
    fn start(shared: Arc<TapShared>) -> anyhow::Result<Self> {
        if !check_accessibility(true) {
            anyhow::bail!(
                "Grant Accessibility permission to Gliff in System Settings -> Privacy & Security -> Accessibility, then click Control again"
            );
        }
        // SAFETY: Configures CoreGraphics connection so background cursor hide
        // works even while Gliff is unfocused or hidden in the menu bar tray,
        // and disables macOS App Nap while edge control is running.
        let activity_token = unsafe {
            gliff_enable_background_cursor();
            gliff_begin_latency_critical_activity() as usize
        };
        let run_loop = Arc::new(Mutex::new(None::<usize>));
        let rl_slot = run_loop.clone();
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<anyhow::Result<()>>(1);

        let join = std::thread::Builder::new()
            .name("gliff-macos-edge-tap".into())
            .spawn(move || {
                let mask: u64 = (1 << K_CG_EVENT_LEFT_MOUSE_DOWN)
                    | (1 << K_CG_EVENT_LEFT_MOUSE_UP)
                    | (1 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
                    | (1 << K_CG_EVENT_RIGHT_MOUSE_UP)
                    | (1 << K_CG_EVENT_MOUSE_MOVED)
                    | (1 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
                    | (1 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
                    | (1 << K_CG_EVENT_KEY_DOWN)
                    | (1 << K_CG_EVENT_KEY_UP)
                    | (1 << K_CG_EVENT_FLAGS_CHANGED)
                    | (1 << K_CG_EVENT_SCROLL_WHEEL)
                    | (1 << K_CG_EVENT_OTHER_MOUSE_DOWN)
                    | (1 << K_CG_EVENT_OTHER_MOUSE_UP)
                    | (1 << K_CG_EVENT_OTHER_MOUSE_DRAGGED);

                let bounds = local_desktop_bounds();
                let mut state = Box::new(TapState {
                    shared,
                    tap_port: std::ptr::null_mut(),
                    bounds,
                    hold_pt: CGPoint {
                        x: (bounds.min_x + bounds.max_x) * 0.5,
                        y: (bounds.min_y + bounds.max_y) * 0.5,
                    },
                    rx: 0.0,
                    ry: 0.0,
                    rw: 1.0,
                    rh: 1.0,
                    last_flags: 0,
                    held_keys: BTreeSet::new(),
                    last_returned: None,
                    entered_at: None,
                    warped_at: None,
                });
                let state_ptr = (&mut *state as *mut TapState) as *mut c_void;

                // SAFETY: Valid callback, bitmask, and pinned heap `TapState`
                // alive for the full duration of `CFRunLoopRun`.
                let tap = unsafe {
                    CGEventTapCreate(
                        K_CG_SESSION_EVENT_TAP,
                        K_CG_HEAD_INSERT_EVENT_TAP,
                        K_CG_EVENT_TAP_OPTION_DEFAULT,
                        mask,
                        event_tap_callback,
                        state_ptr,
                    )
                };
                if tap.is_null() {
                    let _ = ready_tx.send(Err(anyhow::anyhow!(
                        "Could not start macOS event tap (enable Gliff in System Settings -> Privacy & Security -> Accessibility)"
                    )));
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
                    let _ = ready_tx.send(Ok(()));

                    CFRunLoopRun();

                    // Always restore cursor state before tearing down.
                    state.release_to_local();
                    gliff_cursor_show();
                    CGEventTapEnable(tap, false);
                    CFMachPortInvalidate(tap);
                    CFRelease(source);
                    CFRelease(tap);
                    *rl_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    CFRelease(rl);
                }
            })
            .context("spawn macOS edge tap thread")?;

        if let Err(err) = ready_rx
            .recv()
            .context("macOS edge tap exited early")
            .and_then(|r| r)
        {
            if activity_token != 0 {
                // SAFETY: Releases the NSProcessInfo activity token acquired above.
                unsafe { gliff_end_latency_critical_activity(activity_token as *mut c_void) };
            }
            return Err(err);
        }

        Ok(Self {
            run_loop,
            activity_token,
            join: Some(join),
        })
    }
}

impl Drop for EventTapGuard {
    fn drop(&mut self) {
        if let Some(rl_addr) = *self.run_loop.lock().unwrap_or_else(|e| e.into_inner()) {
            // SAFETY: Valid retained CFRunLoopRef from the tap thread.
            unsafe { CFRunLoopStop(rl_addr as CFRunLoopRef) };
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        if self.activity_token != 0 {
            // SAFETY: Releases the NSProcessInfo activity token acquired in `start`.
            unsafe { gliff_end_latency_critical_activity(self.activity_token as *mut c_void) };
            self.activity_token = 0;
        }
    }
}

// ---------------------------------------------------------------------------
// Async SSH `--control` link
// ---------------------------------------------------------------------------

fn run_control_loop(
    side: Side,
    host: String,
    server_bin: String,
    mut keymap: crate::keymap::Keymap,
    mut stopped: oneshot::Receiver<()>,
    report: impl Fn(Report) + Send + 'static,
) -> anyhow::Result<()> {
    let (out_tx, mut out_rx) = unbounded_channel::<ClientMsg>();
    let shared = Arc::new(TapShared {
        side,
        out_tx,
        remote_extent: Mutex::new(None),
        remote_active: AtomicBool::new(false),
    });

    let _tap = EventTapGuard::start(shared.clone())?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let mut delay = RETRY_FIRST;
        loop {
            let started = Instant::now();
            let res = tokio::select! {
                biased;
                _ = &mut stopped => return Ok(()),
                res = connect_once(side, &host, &server_bin, &mut keymap, &shared, &mut out_rx, &report) => res,
            };

            *shared
                .remote_extent
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            let err_msg = res.err().map(|e| format!("{e:#}"));
            report(Report::Disconnected { error: err_msg });

            if started.elapsed() >= STABLE {
                delay = RETRY_FIRST;
            }
            tokio::select! {
                biased;
                _ = &mut stopped => return Ok(()),
                _ = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(RETRY_MAX);
        }
    })
}

async fn connect_once(
    side: Side,
    host: &str,
    server_bin: &str,
    keymap: &mut crate::keymap::Keymap,
    shared: &Arc<TapShared>,
    out_rx: &mut UnboundedReceiver<ClientMsg>,
    report: &impl Fn(Report),
) -> anyhow::Result<()> {
    let mut target = SshTarget::new(host);
    target.server_bin = server_bin.to_owned();
    target.server_args = vec!["--control".into(), side.opposite().name().into()];

    let stream = spawn_ssh(&target).context("start ssh for edge control")?;
    let stderr_tail = stream.stderr_tail();
    let SshStream {
        child: _child,
        stdin,
        stdout,
        ..
    } = stream;

    let with_stderr = |err: anyhow::Error| -> anyhow::Error {
        let lines = stderr_tail
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let detail: Vec<&str> = lines
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        if detail.is_empty() {
            err
        } else {
            anyhow::anyhow!("{} ({})", detail.join(" | "), err)
        }
    };

    let mut reader = Framed::new(stdout);
    let mut writer = Framed::new(stdin);

    let initial_keymap = keymap.borrow_and_update().clone();
    writer
        .write_msg(&ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            keymap: initial_keymap,
            caps: ClientCaps {
                codecs: vec![Codec::H264],
                max_width: 0,
                max_height: 0,
                chroma: vec![],
                features: vec![],
            },
        })
        .await
        .map_err(|e| with_stderr(e.into()))?;

    let (rw, rh) = loop {
        let msg = tokio::time::timeout(SILENCE, reader.read_msg::<ServerMsg>())
            .await
            .map_err(|e| with_stderr(e.into()))?
            .map_err(|e| with_stderr(e.into()))?;
        match msg {
            ServerMsg::HelloAck { outputs, .. } => {
                let out = outputs
                    .first()
                    .context("remote server reported no displays for --control")?;
                let scale = (out.scale_milli as f64 / 1000.0).max(0.5);
                break (
                    (out.width as f64 / scale).max(1.0),
                    (out.height as f64 / scale).max(1.0),
                );
            }
            ServerMsg::Ping { t } => writer
                .write_msg(&ClientMsg::Pong { t })
                .await
                .map_err(|e| with_stderr(e.into()))?,
            ServerMsg::Error { message, .. } => anyhow::bail!("{message}"),
            _ => {}
        }
    };

    // Drain any stale queued input from before connect.
    while out_rx.try_recv().is_ok() {}
    *shared
        .remote_extent
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some((rw, rh));
    report(Report::Connected);

    let mut keepalive = tokio::time::interval(KEEPALIVE);
    let mut last_heard = Instant::now();
    let mut ping_seq: u64 = 1;
    let mut follow_keymap = true;

    loop {
        tokio::select! {
            changed = keymap.changed(), if follow_keymap => match changed {
                Ok(()) => {
                    let text = keymap.borrow_and_update().clone();
                    if !text.is_empty() {
                        writer.write_msg(&ClientMsg::Keymap { keymap: text }).await?;
                    }
                }
                Err(_) => follow_keymap = false,
            },
            msg = reader.read_msg::<ServerMsg>() => {
                let msg = msg?;
                last_heard = Instant::now();
                match msg {
                    ServerMsg::Ping { t } => writer.write_msg(&ClientMsg::Pong { t }).await?,
                    ServerMsg::Error { message, .. } => anyhow::bail!("{message}"),
                    _ => {}
                }
            }
            Some(mut cmd) = out_rx.recv() => {
                // Coalesce consecutive queued PointerMotion updates so high-rate
                // mice and transient Wi-Fi hiccups snap directly to the latest
                // cursor position without replaying stale frames, while keeping
                // strict ordering relative to clicks, scroll, and key events.
                if matches!(cmd, ClientMsg::PointerMotion { .. }) {
                    let mut trailing = None;
                    while let Ok(next) = out_rx.try_recv() {
                        if matches!(next, ClientMsg::PointerMotion { .. }) {
                            cmd = next;
                        } else {
                            trailing = Some(next);
                            break;
                        }
                    }
                    writer.write_msg(&cmd).await?;
                    if let Some(next) = trailing {
                        writer.write_msg(&next).await?;
                    }
                } else {
                    writer.write_msg(&cmd).await?;
                }
            }
            _ = keepalive.tick() => {
                if last_heard.elapsed() > SILENCE {
                    anyhow::bail!("remote machine stopped answering");
                }
                let t = ping_seq;
                ping_seq += 1;
                writer.write_msg(&ClientMsg::Ping { t }).await?;
            }
        }
    }
}
