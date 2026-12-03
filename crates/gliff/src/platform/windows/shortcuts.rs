use std::cell::{OnceCell, RefCell};
use std::io;
use std::ptr;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use concurrent_queue::ConcurrentQueue;
use gtk4::glib;
use libadwaita::{self as adw, prelude::*};
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LWIN, VK_RWIN};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT,
    LLKHF_UP, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_QUIT,
};

use crate::platform::{KEY_LEFTMETA, KEY_RIGHTMETA};

const VK_LEFT_META: u32 = VK_LWIN as u32;
const VK_RIGHT_META: u32 = VK_RWIN as u32;

struct KeyEvent {
    generation: usize,
    code: u32,
    pressed: bool,
}

struct Events {
    // Odd generations capture keys. Changing generation invalidates queued
    // events when focus leaves the video or a different session takes over.
    generation: AtomicUsize,
    pending: ConcurrentQueue<KeyEvent>,
    overflowed: AtomicBool,
}

impl Events {
    fn dispatch(&self, send: &dyn Fn(u32, bool)) {
        if self.overflowed.swap(false, Ordering::AcqRel) {
            self.generation.fetch_add(2, Ordering::AcqRel);
            send(KEY_LEFTMETA, false);
            send(KEY_RIGHTMETA, false);
        }
        while let Ok(event) = self.pending.pop() {
            if event.generation == self.generation.load(Ordering::Acquire) {
                send(event.code, event.pressed);
            }
        }
    }
}

pub struct ShortcutInhibitor {
    events: Arc<Events>,
    send: Rc<dyn Fn(u32, bool)>,
    hook: RefCell<Option<HookThread>>,
    source: RefCell<Option<glib::SourceId>>,
}

impl ShortcutInhibitor {
    pub fn new(_window: &adw::ApplicationWindow, send: impl Fn(u32, bool) + 'static) -> Self {
        Self {
            events: Arc::new(Events {
                generation: AtomicUsize::new(0),
                pending: ConcurrentQueue::bounded(64),
                overflowed: AtomicBool::new(false),
            }),
            send: Rc::new(send),
            hook: RefCell::new(None),
            source: RefCell::new(None),
        }
    }

    pub fn inhibit(&self, window: &adw::ApplicationWindow) {
        if !window.is_active() || self.source.borrow().is_some() {
            return;
        }
        if self.hook.borrow().is_none() {
            match HookThread::start(Arc::clone(&self.events)) {
                Ok(hook) => self.hook.replace(Some(hook)),
                Err(error) => {
                    tracing::warn!(%error, "could not capture Windows logo keys");
                    return;
                }
            };
        }
        self.events.generation.fetch_or(1, Ordering::Release);
        let events = Arc::clone(&self.events);
        let send = Rc::clone(&self.send);
        self.source.replace(Some(glib::timeout_add_local(
            Duration::from_millis(8),
            move || {
                events.dispatch(&*send);
                glib::ControlFlow::Continue
            },
        )));
    }

    pub fn restore(&self, _window: &adw::ApplicationWindow) {
        self.deactivate();
    }

    fn deactivate(&self) {
        // Move past the active generation before releasing remote keys.
        if let Some(source) = self.source.take() {
            self.events.generation.fetch_add(1, Ordering::AcqRel);
            source.remove();
        }
    }

    pub fn shutdown(&self) {
        self.deactivate();
        self.hook.take();
    }

    pub fn discard_pending(&self) {
        self.events.generation.fetch_add(2, Ordering::AcqRel);
    }

    /// Drain before an ordinary GTK event, so a pending Super press reaches
    /// the remote before the key it modifies.
    pub fn dispatch_pending(&self) {
        self.events.dispatch(&*self.send);
    }
}

impl Drop for ShortcutInhibitor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct HookContext {
    events: Arc<Events>,
    pid: u32,
}

thread_local! {
    // WH_KEYBOARD_LL calls back on the thread that installed the hook.
    static HOOK: OnceCell<HookContext> = const { OnceCell::new() };
}

struct HookThread {
    thread: Option<JoinHandle<()>>,
    id: u32,
}

impl HookThread {
    fn start(events: Arc<Events>) -> io::Result<Self> {
        let (ready, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("gliff-keyboard-hook".into())
            .spawn(move || {
                // SAFETY: both functions read identifiers of the caller.
                let (pid, id) = unsafe { (GetCurrentProcessId(), GetCurrentThreadId()) };
                HOOK.with(|hook| {
                    let _ = hook.set(HookContext { events, pid });
                });

                let mut msg = MSG::default();
                // SAFETY: msg is a writable buffer. PeekMessageW creates the
                // thread queue before Drop can post WM_QUIT to it.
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

                if ready.send(Ok(id)).is_ok() {
                    // SAFETY: msg is writable and a null HWND reads the calling
                    // thread's queue. The hook runs during this message pump.
                    while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {}
                }
                // SAFETY: the hook was installed by this thread and is still owned by it.
                unsafe { UnhookWindowsHookEx(hook) };
            })?;
        match started.recv() {
            Ok(Ok(id)) => Ok(Self {
                thread: Some(thread),
                id,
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

impl Drop for HookThread {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        // SAFETY: the hook thread created its queue before returning this ID.
        let posted = unsafe { PostThreadMessageW(self.id, WM_QUIT, 0, 0) } != 0;
        if posted || thread.is_finished() {
            let _ = thread.join();
        } else {
            tracing::warn!(error = %io::Error::last_os_error(), "could not stop keyboard hook thread");
        }
    }
}

unsafe extern "system" fn keyboard_hook(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to the OS-owned event for
        // the duration of this WH_KEYBOARD_LL callback.
        let key = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let code = match key.vkCode {
            VK_LEFT_META => Some(KEY_LEFTMETA),
            VK_RIGHT_META => Some(KEY_RIGHTMETA),
            _ => None,
        };
        if let Some(code) = code {
            let handled = HOOK.with(|hook| {
                let Some(ctx) = hook.get() else {
                    return false;
                };
                let generation = ctx.events.generation.load(Ordering::Acquire);
                if generation & 1 == 0 {
                    return false;
                }
                let mut pid = 0;
                // SAFETY: GetForegroundWindow takes no arguments. The second
                // call receives a live output buffer and validates the HWND.
                let ours = unsafe {
                    let foreground = GetForegroundWindow();
                    !foreground.is_null()
                        && GetWindowThreadProcessId(foreground, &mut pid) != 0
                        && pid == ctx.pid
                };
                if !ours {
                    return false;
                }
                // A bounded, preallocated queue keeps GTK and allocations
                // out of the callback. If full, let the key through locally.
                if ctx
                    .events
                    .pending
                    .push(KeyEvent {
                        generation,
                        code,
                        pressed: key.flags & LLKHF_UP == 0,
                    })
                    .is_ok()
                {
                    true
                } else {
                    ctx.events.overflowed.store(true, Ordering::Release);
                    false
                }
            });
            if handled {
                return 1;
            }
        }
    }
    // SAFETY: pass the original hook parameters to the next procedure.
    unsafe { CallNextHookEx(ptr::null_mut(), ncode, wparam, lparam) }
}
