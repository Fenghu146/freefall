//! The user-input monitor: WH_KEYBOARD_LL and WH_MOUSE_LL on a thread of its
//! own with a message loop. Every event is passed on (CallNextHookEx); a copy
//! goes to the session through a channel, via [`crate::hooks`]. Esc twice
//! stops everything; other user input while the agent works takes over.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use freefall_client_core::safety::{EVENT_TAG, KillSwitch, UserEvent, UserEventKind};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_QUIT,
};

use crate::hooks::{self, Pumped};

static SINK: OnceLock<Mutex<Option<Sender<UserEvent>>>> = OnceLock::new();
/// Set when GetMessageW fails on the hook thread (the hooks are gone).
static LOST: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
static REPORTED_STOP: AtomicBool = AtomicBool::new(false);
static ESCAPES: OnceLock<Mutex<KillSwitch>> = OnceLock::new();

/// GUI Stop and double-Esc use the same latch. The worker checks it during
/// input, not just once it has returned to the event loop. Never clear the
/// latch just because the Stop event has been drained.
pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst) || LOST.load(Ordering::SeqCst)
}

static CLOCK: OnceLock<Instant> = OnceLock::new();

fn now() -> f64 {
    CLOCK.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// Key or button presses, mouse movements and scrolls by the user (not the agent's own
/// tagged input), counted on the hook thread. Drive mode reads it between
/// typed characters to stop a long line at once (`keys::TypingWatch`); the
/// events still go to the session, which decides Esc twice or a takeover.
static USER_INPUT: AtomicU64 = AtomicU64::new(0);

/// The user-input count; `u64::MAX` after Stop or if the hooks are lost (Esc twice can
/// no longer be seen, so typing stops).
pub fn user_input_count() -> u64 {
    if stop_requested() {
        return u64::MAX;
    }
    USER_INPUT.load(Ordering::SeqCst)
}

fn forward(e: Option<UserEvent>) {
    if let Some(e) = &e {
        if hooks::counts_as_user_input(e) || (e.tag != EVENT_TAG && e.kind == UserEventKind::MouseMove) {
            USER_INPUT.fetch_add(1, Ordering::SeqCst);
        }
        if e.tag != EVENT_TAG
            && let UserEventKind::KeyDown { escape: true } = e.kind
            && let Ok(mut escapes) = ESCAPES.get_or_init(|| Mutex::new(KillSwitch::new())).lock()
            && escapes.on_escape(e.t)
        {
            request_stop();
        }
    }
    if let (Some(e), Some(sink)) = (e, SINK.get())
        && let Ok(guard) = sink.lock()
        && let Some(tx) = guard.as_ref()
    {
        let _ = tx.send(e);
    }
}

unsafe extern "system" fn keyboard(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        forward(hooks::keyboard(wparam.0 as u32, k.vkCode, k.dwExtraInfo, now()));
    }
    // SAFETY: always pass the event on; the monitor never swallows input.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT.
        let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        forward(hooks::mouse(wparam.0 as u32, m.dwExtraInfo, now()));
    }
    // SAFETY: as above.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub struct Monitor {
    rx: Receiver<UserEvent>,
    thread: u32,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Monitor {
    /// Install both hooks. One monitor per process.
    pub fn start() -> Result<Monitor, String> {
        let (tx, rx) = channel();
        let sink = SINK.get_or_init(|| Mutex::new(None));
        {
            let mut sink = sink.lock().map_err(|_| "monitor: poisoned")?;
            if sink.is_some() {
                return Err("monitor: another input monitor is active".into());
            }
            *sink = Some(tx);
        }
        LOST.store(false, Ordering::SeqCst);
        STOP.store(false, Ordering::SeqCst);
        REPORTED_STOP.store(false, Ordering::SeqCst);
        if let Ok(mut escapes) = ESCAPES.get_or_init(|| Mutex::new(KillSwitch::new())).lock() {
            *escapes = KillSwitch::new();
        }
        now();
        let (ready_tx, ready_rx) = channel::<Result<u32, String>>();
        let worker = std::thread::Builder::new()
            .name("freefall-input-monitor".into())
            .spawn(move || {
                // SAFETY: hooks are installed and removed on this thread, which
                // runs the message loop they need.
                unsafe {
                    let module = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
                    let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), module, 0);
                    let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), module, 0);
                    let (kb, ms) = match (kb, ms) {
                        (Ok(kb), Ok(ms)) => (kb, ms),
                        (kb, ms) => {
                            if let Ok(h) = kb {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            if let Ok(h) = ms {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            let _ = ready_tx.send(Err("monitor: cannot install the low-level hooks".into()));
                            return;
                        }
                    };
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    let _ = ready_tx.send(Ok(GetCurrentThreadId()));
                    loop {
                        match hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) {
                            Pumped::Message => {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                            Pumped::Quit => break,
                            Pumped::Failed => {
                                // Never spin on -1: end the loop and stop the session.
                                LOST.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                    }
                    let _ = UnhookWindowsHookEx(kb);
                    let _ = UnhookWindowsHookEx(ms);
                    LOST.store(true, Ordering::SeqCst);
                }
            })
            .map_err(|e| {
                if let Ok(mut sink) = sink.lock() {
                    *sink = None;
                }
                format!("monitor: {e}")
            })?;
        let thread = match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(id)) => id,
            Ok(Err(why)) => {
                let _ = worker.join();
                if let Ok(mut sink) = sink.lock() {
                    *sink = None;
                }
                LOST.store(true, Ordering::SeqCst);
                return Err(why);
            }
            Err(_) => {
                // A hung startup may still own a hook thread. Keep the
                // guard latched and refuse this and subsequent sessions.
                LOST.store(true, Ordering::SeqCst);
                return Err("monitor: hook thread did not start".into());
            }
        };
        Ok(Monitor {
            rx,
            thread,
            worker: Some(worker),
        })
    }

    /// Everything the user did since the last call. If the hook thread died,
    /// Esc twice can no longer be seen: report it as pressed (fail-safe).
    pub fn drain(&self) -> Vec<UserEvent> {
        let mut events: Vec<UserEvent> = self.rx.try_iter().collect();
        if stop_requested() && !REPORTED_STOP.swap(true, Ordering::SeqCst) {
            events.push(hooks::stop_event(now()));
        }
        events
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // SAFETY: ends the hook thread's message loop; it unhooks itself.
        // Do not let a second monitor replace the shared sink until the old
        // worker is finished. If WM_QUIT fails we cannot assume it is gone.
        let posted = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok();
        if let Some(worker) = self.worker.take() {
            if posted || worker.is_finished() {
                let _ = worker.join();
                if let Some(sink) = SINK.get()
                    && let Ok(mut g) = sink.lock()
                {
                    *g = None;
                }
                // The safety latch belongs to this ended session; direct
                // backend tests and the next independent session start clean.
                STOP.store(false, Ordering::SeqCst);
                LOST.store(false, Ordering::SeqCst);
            } else {
                LOST.store(true, Ordering::SeqCst);
            }
        }
    }
}
