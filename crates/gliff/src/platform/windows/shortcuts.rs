use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use concurrent_queue::ConcurrentQueue;
use gdk4_win32::Win32Surface;
use gtk4::glib;
use libadwaita::{self as adw, prelude::*};
use windows_sys::Win32::Foundation::{
    HANDLE, LPARAM, LRESULT, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL,
    VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, MsgWaitForMultipleObjects, PeekMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_UP,
    MSG, PM_NOREMOVE, PM_REMOVE, QS_ALLINPUT, WH_KEYBOARD_LL, WM_QUIT,
};

use super::KeyRoute;
use crate::platform::{KEY_LEFTMETA, KEY_RIGHTMETA};

const VK_LEFT_META: u32 = VK_LWIN as u32;
const VK_RIGHT_META: u32 = VK_RWIN as u32;

enum HookEvent {
    Logo {
        generation: usize,
        code: u32,
        pressed: bool,
        time: u32,
    },
    Sync {
        generation: usize,
        vk: u32,
        pressed: bool,
        idle_ticks: u8,
    },
}

impl HookEvent {
    fn generation(&self) -> usize {
        match *self {
            Self::Logo { generation, .. } | Self::Sync { generation, .. } => generation,
        }
    }
}

fn normalize_sync_vk(vk: u32) -> u32 {
    match vk as u16 {
        VK_LSHIFT | VK_RSHIFT => u32::from(VK_SHIFT),
        VK_LCONTROL | VK_RCONTROL => u32::from(VK_CONTROL),
        VK_LMENU | VK_RMENU => u32::from(VK_MENU),
        _ => vk,
    }
}

struct Events {
    // Odd generations capture keys. Changing generation invalidates queued
    // events when focus leaves the video or a different session takes over.
    generation: AtomicUsize,
    target_hwnd: AtomicUsize,
    pending: ConcurrentQueue<HookEvent>,
    overflowed: AtomicBool,
}

struct Dispatcher {
    events: Arc<Events>,
    buffered: RefCell<VecDeque<HookEvent>>,
    send: Box<dyn Fn(u32, bool, Option<u32>)>,
}

impl Dispatcher {
    fn new(send: impl Fn(u32, bool, Option<u32>) + 'static) -> Self {
        Self {
            events: Arc::new(Events {
                generation: AtomicUsize::new(0),
                target_hwnd: AtomicUsize::new(0),
                pending: ConcurrentQueue::bounded(512),
                overflowed: AtomicBool::new(false),
            }),
            buffered: RefCell::new(VecDeque::with_capacity(512)),
            send: Box::new(send),
        }
    }

    fn discard_pending(&self) {
        self.events.generation.fetch_add(2, Ordering::AcqRel);
        self.buffered.borrow_mut().clear();
        // Purge queued events while overflowed is still closed so the hook
        // thread cannot enqueue a new-generation event that gets dropped here.
        while self.events.pending.pop().is_ok() {}
        self.events.overflowed.store(false, Ordering::Release);
    }

    fn drain_into_buffer(&self) -> Option<usize> {
        let generation = self.events.generation.load(Ordering::Acquire);
        if generation & 1 == 0 {
            return None;
        }
        {
            let mut buffered = self.buffered.borrow_mut();
            while let Ok(event) = self.events.pending.pop() {
                if event.generation() == generation {
                    buffered.push_back(event);
                }
            }
        }
        // Check overflow after draining so an overflow triggered mid-drain
        // cannot allow a later event to slip past a dropped marker.
        if self.events.overflowed.load(Ordering::Acquire) {
            self.discard_pending();
            (self.send)(KEY_LEFTMETA, false, None);
            (self.send)(KEY_RIGHTMETA, false, None);
            return None;
        }
        Some(generation)
    }

    fn emit_logo(&self, generation: usize, code: u32, pressed: bool, time: u32) {
        // A release hotkey can invalidate the queue from inside send.
        if generation == self.events.generation.load(Ordering::Acquire) {
            (self.send)(code, pressed, Some(time));
        }
    }

    fn dispatch_for_key(&self, vk: u32, pressed: bool, fallback_time: Option<u32>) {
        let Some(_generation) = self.drain_into_buffer() else {
            return;
        };
        let norm_vk = normalize_sync_vk(vk);
        let sync_pos = self.buffered.borrow().iter().position(|event| {
            matches!(
                *event,
                HookEvent::Sync {
                    vk: ev_vk,
                    pressed: ev_pressed,
                    ..
                } if ev_vk == norm_vk && ev_pressed == pressed
            )
        });
        if let Some(mut remaining) = sync_pos {
            loop {
                let event = self.buffered.borrow_mut().pop_front();
                let Some(event) = event else { break };
                if remaining == 0 {
                    // Consumed the exact hardware-order Sync marker for this GTK key;
                    // leave any later Logo events queued until after GTK forwards it.
                    break;
                }
                remaining -= 1;
                if let HookEvent::Logo {
                    generation,
                    code,
                    pressed,
                    time,
                } = event
                {
                    self.emit_logo(generation, code, pressed, time);
                }
            }
            return;
        }
        // Fallback when no Sync marker was queued for this key: drain Logo events
        // up to fallback_time without crossing a Sync marker for another GTK key.
        loop {
            let event = {
                let mut buffered = self.buffered.borrow_mut();
                match buffered.front() {
                    Some(HookEvent::Logo { time, .. })
                        if fallback_time
                            .is_none_or(|limit| (limit.wrapping_sub(*time) as i32) >= 0) =>
                    {
                        buffered.pop_front()
                    }
                    _ => None,
                }
            };
            let Some(HookEvent::Logo {
                generation,
                code,
                pressed,
                time,
            }) = event
            else {
                break;
            };
            self.emit_logo(generation, code, pressed, time);
        }
    }

    fn dispatch_idle(&self) {
        let Some(_generation) = self.drain_into_buffer() else {
            return;
        };
        loop {
            let next = {
                let mut buffered = self.buffered.borrow_mut();
                match buffered.front_mut() {
                    Some(HookEvent::Logo { .. }) => buffered.pop_front(),
                    Some(HookEvent::Sync { idle_ticks, .. }) => {
                        if *idle_ticks >= 16 {
                            // Survived ~128 ms of idle cycles without a
                            // matching GTK key event; expire the orphaned marker.
                            buffered.pop_front()
                        } else {
                            // Keep a queued Sync marker across idle ticks while
                            // GTK finishes delivering the corresponding key event.
                            *idle_ticks += 1;
                            None
                        }
                    }
                    None => None,
                }
            };
            match next {
                Some(HookEvent::Logo {
                    generation,
                    code,
                    pressed,
                    time,
                }) => self.emit_logo(generation, code, pressed, time),
                Some(HookEvent::Sync { .. }) => continue,
                None => break,
            }
        }
    }
}

pub struct ShortcutInhibitor {
    dispatcher: Rc<Dispatcher>,
    hook: RefCell<Option<HookThread>>,
    source: RefCell<Option<glib::SourceId>>,
}

impl ShortcutInhibitor {
    pub fn new(
        _window: &adw::ApplicationWindow,
        send: impl Fn(u32, bool, Option<u32>) + 'static,
    ) -> Self {
        Self {
            dispatcher: Rc::new(Dispatcher::new(send)),
            hook: RefCell::new(None),
            source: RefCell::new(None),
        }
    }

    pub fn inhibit(&self, window: &adw::ApplicationWindow) {
        if !window.is_active() || self.source.borrow().is_some() {
            return;
        }
        let Some(surface) = window.surface().and_downcast::<Win32Surface>() else {
            return;
        };
        let hwnd = surface.handle().0;
        if hwnd.is_null() {
            return;
        }
        let events = &self.dispatcher.events;
        if self.hook.borrow().is_none() {
            match HookThread::start(Arc::clone(events)) {
                Ok(hook) => self.hook.replace(Some(hook)),
                Err(error) => {
                    tracing::warn!(%error, "could not capture Windows logo keys");
                    return;
                }
            };
        }
        events.target_hwnd.store(hwnd as usize, Ordering::Release);
        events.generation.fetch_or(1, Ordering::Release);
        let dispatcher = self.dispatcher.clone();
        // Let GDK handle ready keyboard events before draining the rest.
        self.source.replace(Some(glib::timeout_add_local_full(
            Duration::from_millis(8),
            glib::Priority::DEFAULT_IDLE,
            move || {
                dispatcher.dispatch_idle();
                glib::ControlFlow::Continue
            },
        )));
    }

    pub fn restore(&self, _window: &adw::ApplicationWindow) {
        self.deactivate();
    }

    fn deactivate(&self) {
        self.dispatcher
            .events
            .target_hwnd
            .store(0, Ordering::Release);
        if let Some(source) = self.source.take() {
            self.dispatcher
                .events
                .generation
                .fetch_add(1, Ordering::AcqRel);
            source.remove();
        }
        self.discard_pending();
        while self.dispatcher.events.pending.pop().is_ok() {}
    }

    pub fn shutdown(&self) {
        self.deactivate();
        self.hook.take();
    }

    pub fn discard_pending(&self) {
        self.dispatcher.discard_pending();
    }

    /// Deliver the hook events that preceded this GTK keyboard event in
    /// hardware order.
    pub fn dispatch_pending_for_key(&self, vk: u32, pressed: bool, fallback_time: Option<u32>) {
        self.dispatcher.dispatch_for_key(vk, pressed, fallback_time);
    }
}

impl Drop for ShortcutInhibitor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct HookContext {
    events: Arc<Events>,
    left_route: Cell<KeyRoute>,
    right_route: Cell<KeyRoute>,
}

impl HookContext {
    fn handle_key(&self, key: &KBDLLHOOKSTRUCT, foreground: impl FnOnce() -> usize) -> bool {
        let pressed = key.flags & LLKHF_UP == 0;
        let (code, route) = match key.vkCode {
            VK_LEFT_META => (KEY_LEFTMETA, &self.left_route),
            VK_RIGHT_META => (KEY_RIGHTMETA, &self.right_route),
            vk => {
                // Never swallow non-logo keys; record an ordering marker for
                // every key in an active capture so plain keys never consume a
                // later chord's marker, and treat queue overflow as fatal to
                // the current generation so a dropped marker cannot reorder keys.
                let generation = self.events.generation.load(Ordering::Acquire);
                if generation & 1 != 0 {
                    let target = self.events.target_hwnd.load(Ordering::Acquire);
                    if target != 0 && foreground() == target {
                        let _ = self.queue_event(HookEvent::Sync {
                            generation,
                            vk: normalize_sync_vk(vk),
                            pressed,
                            idle_ticks: 0,
                        });
                    }
                }
                return false;
            }
        };

        let previous = route.get();
        let queued = match (pressed, previous) {
            (true, KeyRoute::Up) | (false, KeyRoute::Remote) => {
                let generation = self.events.generation.load(Ordering::Acquire);
                generation & 1 != 0
                    && (!pressed || {
                        let target = self.events.target_hwnd.load(Ordering::Acquire);
                        target != 0 && foreground() == target
                    })
                    && self.queue_event(HookEvent::Logo {
                        generation,
                        code,
                        pressed,
                        time: key.time,
                    })
            }
            _ => false,
        };
        let (next, swallow) = previous.transition(pressed, queued);
        route.set(next);
        swallow
    }

    fn queue_event(&self, event: HookEvent) -> bool {
        // Once this generation has overflowed, refuse further events until the
        // main thread invalidates the generation so a later event can never
        // take a freed slot after a dropped Sync or Logo event.
        if self.events.overflowed.load(Ordering::Acquire) {
            return false;
        }
        // The bounded queue keeps GTK and allocations out of the callback.
        let queued = self.events.pending.push(event).is_ok();
        if !queued {
            self.events.overflowed.store(true, Ordering::Release);
        }
        queued
    }
}

thread_local! {
    // WH_KEYBOARD_LL calls back on the thread that installed the hook.
    static HOOK: OnceCell<HookContext> = const { OnceCell::new() };
}

struct HookThread {
    thread: Option<JoinHandle<()>>,
    shutdown_event: Arc<OwnedHandle>,
}

impl HookThread {
    fn start(events: Arc<Events>) -> io::Result<Self> {
        // SAFETY: null attributes select the default security descriptor.
        // A null name creates a private, initially unsignaled manual-reset event.
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateEventW returned a valid handle owned by this function.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let shutdown_event = Arc::new(event);
        let thread_event = shutdown_event.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("gliff-keyboard-hook".into())
            .spawn(move || {
                let mut msg = MSG::default();
                // SAFETY: msg is writable. This call creates the thread's message queue.
                unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE) };
                // SAFETY: a null name selects the executable containing the
                // hook procedure. The procedure has the Win32 hook ABI.
                let hook = unsafe {
                    let module = GetModuleHandleW(ptr::null());
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0)
                };
                if hook.is_null() {
                    let _ = ready.send(Err(io::Error::last_os_error()));
                    return;
                }

                // Sample physical logo key state after installing the hook and
                // before pumping callbacks, so a Win key already held locally
                // stays Local across repeats until Windows receives its keyup.
                let initial_route = |vk: u16| {
                    // SAFETY: GetAsyncKeyState queries the physical key state.
                    if unsafe { GetAsyncKeyState(i32::from(vk)) } < 0 {
                        KeyRoute::Local
                    } else {
                        KeyRoute::Up
                    }
                };
                HOOK.with(|ctx| {
                    let _ = ctx.set(HookContext {
                        events,
                        left_route: Cell::new(initial_route(VK_LWIN)),
                        right_route: Cell::new(initial_route(VK_RWIN)),
                    });
                });

                if ready.send(Ok(())).is_ok() {
                    pump_messages(thread_event.as_raw_handle(), &mut msg);
                }
                // SAFETY: the hook was installed by this thread and is still owned by it.
                unsafe { UnhookWindowsHookEx(hook) };
            })?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self {
                thread: Some(thread),
                shutdown_event,
            }),
            result => {
                let _ = thread.join();
                Err(result.ok().and_then(Result::err).unwrap_or_else(|| {
                    io::Error::other("keyboard hook thread exited during startup")
                }))
            }
        }
    }
}

fn pump_messages(shutdown_event: HANDLE, msg: &mut MSG) {
    loop {
        // SAFETY: the owner keeps the single event handle open until this thread exits.
        let ready =
            unsafe { MsgWaitForMultipleObjects(1, &shutdown_event, 0, INFINITE, QS_ALLINPUT) };
        if ready == WAIT_OBJECT_0 {
            return;
        }
        if ready != WAIT_OBJECT_0 + 1 {
            tracing::warn!(error = %io::Error::last_os_error(), "keyboard hook message wait failed");
            return;
        }

        // SAFETY: msg is writable and a null HWND reads the calling thread's queue.
        while unsafe { PeekMessageW(msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            // SAFETY: the event handle is still open. Check it even during sustained input.
            let running = unsafe { WaitForSingleObject(shutdown_event, 0) } == WAIT_TIMEOUT;
            if msg.message == WM_QUIT || !running {
                return;
            }
            // SAFETY: PeekMessageW initialized this MSG on the receiving thread.
            unsafe {
                TranslateMessage(msg);
                DispatchMessageW(msg);
            }
        }
    }
}

impl Drop for HookThread {
    fn drop(&mut self) {
        // SAFETY: this private event is still open and was created with modify access.
        if unsafe { SetEvent(self.shutdown_event.as_raw_handle()) } == 0 {
            tracing::warn!(error = %io::Error::last_os_error(), "could not signal keyboard hook shutdown");
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // OwnedHandle closes the event after the hook thread has exited.
    }
}

unsafe extern "system" fn keyboard_hook(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to the OS-owned event for
        // the duration of this WH_KEYBOARD_LL callback.
        let key = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        if HOOK.with(|hook| {
            hook.get().is_some_and(|ctx| {
                ctx.handle_key(key, || {
                    // SAFETY: this function takes no arguments and returns a borrowed HWND.
                    unsafe { GetForegroundWindow() as usize }
                })
            })
        }) {
            return 1;
        }
    }
    // SAFETY: pass the original hook parameters to the next procedure.
    unsafe { CallNextHookEx(ptr::null_mut(), ncode, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_releases_follow_their_press_across_a_focus_change() {
        let dispatcher = Dispatcher::new(|_, _, _| {});
        let events = &dispatcher.events;
        events.generation.store(1, Ordering::Relaxed);
        events.target_hwnd.store(1, Ordering::Relaxed);
        let hook = HookContext {
            events: events.clone(),
            left_route: Cell::new(KeyRoute::Up),
            right_route: Cell::new(KeyRoute::Up),
        };
        let left_down = KBDLLHOOKSTRUCT {
            vkCode: VK_LEFT_META,
            ..Default::default()
        };
        let left_up = KBDLLHOOKSTRUCT {
            flags: LLKHF_UP,
            ..left_down
        };
        let right_up = KBDLLHOOKSTRUCT {
            vkCode: VK_RIGHT_META,
            ..left_up
        };

        assert!(!hook.handle_key(&left_down, || 2));
        assert!(!hook.handle_key(&left_down, || 1));
        assert!(!hook.handle_key(&left_up, || 1));
        assert!(hook.handle_key(&left_down, || 1));
        assert!(!hook.handle_key(&right_up, || 1));
        assert!(hook.handle_key(&left_up, || 2));
        assert!(hook.handle_key(&left_down, || 1));
        events.target_hwnd.store(0, Ordering::Relaxed);
        events.generation.store(2, Ordering::Relaxed);
        assert!(hook.handle_key(&left_up, || 2));
        assert!(!hook.handle_key(&left_up, || 2));

        for pressed in [true, false, true] {
            let HookEvent::Logo {
                code,
                pressed: ev_pressed,
                ..
            } = events.pending.pop().unwrap()
            else {
                panic!("expected logo event");
            };
            assert_eq!((code, ev_pressed), (KEY_LEFTMETA, pressed));
        }
        assert!(events.pending.is_empty());
    }

    #[test]
    fn sync_marker_preserves_chord_order_even_with_later_gtk_message_time() {
        let forwarded = Rc::new(RefCell::new(Vec::new()));
        let dispatcher = Dispatcher::new({
            let forwarded = forwarded.clone();
            move |code, pressed, time| forwarded.borrow_mut().push((code, pressed, time))
        });
        dispatcher.events.generation.store(1, Ordering::Relaxed);
        dispatcher.events.target_hwnd.store(1, Ordering::Relaxed);
        let hook = HookContext {
            events: dispatcher.events.clone(),
            left_route: Cell::new(KeyRoute::Up),
            right_route: Cell::new(KeyRoute::Up),
        };
        let win_down = KBDLLHOOKSTRUCT {
            vkCode: VK_LEFT_META,
            time: 100,
            ..Default::default()
        };
        let key_k_down = KBDLLHOOKSTRUCT {
            vkCode: u32::from(b'K'),
            time: 120,
            ..Default::default()
        };
        let win_up = KBDLLHOOKSTRUCT {
            vkCode: VK_LEFT_META,
            flags: LLKHF_UP,
            time: 140,
            ..Default::default()
        };

        assert!(hook.handle_key(&win_down, || 1));
        assert!(!hook.handle_key(&key_k_down, || 1));
        assert!(hook.handle_key(&win_up, || 1));

        // Even if GTK's GetMessageTime() already advanced to 200 (past win_up's 140),
        // the Sync marker stops dispatch right before K down so Super stays held.
        dispatcher.dispatch_for_key(u32::from(b'K'), true, Some(200));
        assert_eq!(*forwarded.borrow(), [(KEY_LEFTMETA, true, Some(100))]);

        dispatcher.dispatch_idle();
        assert_eq!(
            *forwarded.borrow(),
            [
                (KEY_LEFTMETA, true, Some(100)),
                (KEY_LEFTMETA, false, Some(140)),
            ]
        );
    }

    #[test]
    fn plain_key_before_super_chord_does_not_pull_super_ahead_of_it() {
        let forwarded = Rc::new(RefCell::new(Vec::new()));
        let dispatcher = Dispatcher::new({
            let forwarded = forwarded.clone();
            move |code, pressed, time| forwarded.borrow_mut().push((code, pressed, time))
        });
        dispatcher.events.generation.store(1, Ordering::Relaxed);
        dispatcher.events.target_hwnd.store(1, Ordering::Relaxed);
        let hook = HookContext {
            events: dispatcher.events.clone(),
            left_route: Cell::new(KeyRoute::Up),
            right_route: Cell::new(KeyRoute::Up),
        };
        let key_k_down = KBDLLHOOKSTRUCT {
            vkCode: u32::from(b'K'),
            time: 50,
            ..Default::default()
        };
        let key_k_up = KBDLLHOOKSTRUCT {
            flags: LLKHF_UP,
            time: 60,
            ..key_k_down
        };
        let win_down = KBDLLHOOKSTRUCT {
            vkCode: VK_LEFT_META,
            time: 100,
            ..Default::default()
        };
        let chord_k_down = KBDLLHOOKSTRUCT {
            vkCode: u32::from(b'K'),
            time: 120,
            ..Default::default()
        };
        let win_up = KBDLLHOOKSTRUCT {
            vkCode: VK_LEFT_META,
            flags: LLKHF_UP,
            time: 140,
            ..Default::default()
        };

        assert!(!hook.handle_key(&key_k_down, || 1));
        assert!(!hook.handle_key(&key_k_up, || 1));
        assert!(hook.handle_key(&win_down, || 1));
        assert!(!hook.handle_key(&chord_k_down, || 1));
        assert!(hook.handle_key(&win_up, || 1));

        // An immediate idle tick must not discard the fresh plain-K Sync
        // marker and pull Win down ahead of plain K.
        dispatcher.dispatch_idle();
        assert!(forwarded.borrow().is_empty());

        // Plain K down and up arrive first; neither should emit Win down.
        dispatcher.dispatch_for_key(u32::from(b'K'), true, Some(200));
        dispatcher.dispatch_for_key(u32::from(b'K'), false, Some(200));
        assert!(forwarded.borrow().is_empty());

        // Chord K down emits Win down and stops before Win up.
        dispatcher.dispatch_for_key(u32::from(b'K'), true, Some(200));
        assert_eq!(*forwarded.borrow(), [(KEY_LEFTMETA, true, Some(100))]);

        dispatcher.dispatch_idle();
        assert_eq!(
            *forwarded.borrow(),
            [
                (KEY_LEFTMETA, true, Some(100)),
                (KEY_LEFTMETA, false, Some(140)),
            ]
        );
    }

    #[test]
    fn sync_overflow_blocks_subsequent_events_and_invalidates_generation() {
        let forwarded = Rc::new(RefCell::new(Vec::new()));
        let dispatcher = Dispatcher::new({
            let forwarded = forwarded.clone();
            move |code, pressed, time| forwarded.borrow_mut().push((code, pressed, time))
        });
        dispatcher.events.generation.store(1, Ordering::Relaxed);
        dispatcher.events.target_hwnd.store(1, Ordering::Relaxed);
        let hook = HookContext {
            events: dispatcher.events.clone(),
            left_route: Cell::new(KeyRoute::Up),
            right_route: Cell::new(KeyRoute::Up),
        };
        let key_k_down = KBDLLHOOKSTRUCT {
            vkCode: u32::from(b'K'),
            time: 10,
            ..Default::default()
        };
        let win_down = KBDLLHOOKSTRUCT {
            vkCode: VK_LEFT_META,
            time: 20,
            ..Default::default()
        };
        for _ in 0..513 {
            assert!(!hook.handle_key(&key_k_down, || 1));
        }
        assert!(dispatcher.events.overflowed.load(Ordering::Acquire));

        // Even if a slot opens before drain finishes, overflowed refuses new pushes.
        assert!(dispatcher.events.pending.pop().is_ok());
        assert!(!hook.handle_key(&win_down, || 1));

        dispatcher.dispatch_for_key(u32::from(b'K'), true, Some(50));
        assert_eq!(
            *forwarded.borrow(),
            [(KEY_LEFTMETA, false, None), (KEY_RIGHTMETA, false, None)]
        );
    }

    #[test]
    fn gtk_key_between_logo_press_and_release_keeps_super_held_across_rollover() {
        let forwarded = Rc::new(RefCell::new(Vec::new()));
        let dispatcher = Dispatcher::new({
            let forwarded = forwarded.clone();
            move |code, pressed, time| forwarded.borrow_mut().push((code, pressed, time))
        });
        dispatcher.events.generation.store(1, Ordering::Relaxed);
        for (pressed, time) in [(true, u32::MAX - 1), (false, 1)] {
            assert!(dispatcher
                .events
                .pending
                .push(HookEvent::Logo {
                    generation: 1,
                    code: KEY_LEFTMETA,
                    pressed,
                    time,
                })
                .is_ok());
        }
        dispatcher.dispatch_for_key(u32::from(b'A'), true, Some(0));
        assert_eq!(
            *forwarded.borrow(),
            [(KEY_LEFTMETA, true, Some(u32::MAX - 1))]
        );
        dispatcher.dispatch_idle();
        assert_eq!(
            *forwarded.borrow(),
            [
                (KEY_LEFTMETA, true, Some(u32::MAX - 1)),
                (KEY_LEFTMETA, false, Some(1)),
            ]
        );
    }
}
