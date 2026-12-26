//! Native request launcher, task lifecycle and the UI event pump. The
//! companion itself and its paint code live in overlay.rs.
use super::native::*;
use super::overlay::HudWindows;
use super::task::{WorkerEvent, run_task};
use super::{ACTION_MESSAGE, ACTION_MIC, ACTION_OPEN, ACTION_STOP, MAIN_WINDOW};
use crate::hud::{self, Phase};
use crate::win::monitor;
use freefall_client_core::protocol::Mode;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const LAUNCHER_CLASS: PCWSTR = w!("FreefallLauncher");
const TIMER: usize = 1;
const REQUEST: i32 = 101;
const MODE_SELECT: i32 = 102;
const PRIVATE: i32 = 103;
const START: i32 = 104;
const RESET: i32 = 105;
const REPORT: i32 = 106;
const TALK: i32 = 107;
const DEMO: i32 = 108;
const MIC_SETTINGS: i32 = 109;
const LAUNCHER_WIDTH: i32 = 580;
const LAUNCHER_HEIGHT: i32 = 490;
const MAX_REPORT_CHARS: usize = 6_000;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

struct App {
    hwnd: HWND,
    hud: HudWindows,
    worker: Option<JoinHandle<()>>,
    rx: Receiver<WorkerEvent>,
    tx: mpsc::SyncSender<WorkerEvent>,
    stop: Arc<AtomicBool>,
    mic_stop: Arc<AtomicBool>,
    mic_active: bool,
    closing: bool,
    point_until: Option<Instant>,
    caption_until: Option<Instant>,
    report: String,
    caption: String,
    scope: String,
    screen_active: bool,
    last_frame: Option<Instant>,
    stop_ack: bool,
    pending_consent: Option<mpsc::SyncSender<bool>>,
    phase: Phase,
    brain: Option<String>,
    font: HFONT,
    demo: bool,
}

impl App {
    fn new(hwnd: HWND, brain: Option<String>) -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel(64);
        Ok(Self {
            hwnd,
            hud: HudWindows::new()?,
            worker: None,
            rx,
            tx,
            stop: Arc::new(AtomicBool::new(false)),
            mic_stop: Arc::new(AtomicBool::new(false)),
            mic_active: false,
            closing: false,
            point_until: None,
            caption_until: None,
            report: String::new(),
            caption: String::new(),
            scope: String::new(),
            screen_active: false,
            last_frame: None,
            stop_ack: false,
            pending_consent: None,
            phase: Phase::Connecting,
            brain,
            font: HFONT::default(),
            demo: false,
        })
    }

    fn apply_phase(&mut self, phase: Phase, detail: &str) {
        self.phase = phase;
        // Only device state and successful client capture can set these
        // indicators. Provider text is never used as permission state.
        let screen = if self.screen_active {
            "Screen active"
        } else {
            "Screen pending"
        };
        let mic = if self.mic_active { "Mic active" } else { "Mic off" };
        let notice = if detail.is_empty() {
            String::new()
        } else {
            format!(" · {detail}")
        };
        self.hud
            .set_phase(phase, &format!("{screen} · {mic} · {}{notice}", self.scope));
    }

    fn append_report(&mut self, line: &str) {
        if !self.report.is_empty() {
            self.report.push_str("\r\n");
        }
        self.report.push_str(line);
        self.report = self
            .report
            .chars()
            .rev()
            .take(MAX_REPORT_CHARS)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if self.pending_consent.is_none() {
            set_child_text(self.hwnd, REPORT, &self.report);
        }
    }

    fn new_task(&mut self, talk: bool) -> Result<(), String> {
        if self.worker.is_some() {
            return Err("A Freefall session is still running".into());
        }
        let selection = child_handle(self.hwnd, MODE_SELECT).map_or(0, |combo| unsafe {
            SendMessageW(combo, CB_GETCURSEL, None, None).0.max(0) as usize
        });
        let mode = hud::MODES.get(selection).map(|m| m.1).unwrap_or(Mode::Guide);
        let private = child_text(self.hwnd, PRIVATE);
        let request = child_text(self.hwnd, REQUEST);
        let mut args = hud::task_args(
            if talk { "voice" } else { &request },
            mode,
            &private,
            self.brain.as_deref(),
        )?;
        if talk {
            args.text = None;
        }
        self.stop = Arc::new(AtomicBool::new(false));
        self.mic_stop = Arc::new(AtomicBool::new(false));
        self.mic_active = false;
        self.screen_active = false;
        self.last_frame = None;
        self.stop_ack = false;
        self.scope = match &args.private {
            Some(name) => format!("Private: {name}"),
            None => "Primary display".into(),
        };
        self.caption.clear();
        self.report.clear();
        set_child_text(self.hwnd, REPORT, "");
        self.demo = false;
        self.hud.clear_point();
        self.hud.clear_caption();
        self.caption_until = None;
        self.point_until = None;
        self.hud.controls(false, true)?;
        self.hud.show()?;
        self.apply_phase(
            Phase::Connecting,
            if talk {
                "Preparing voice · mic not yet recording"
            } else {
                "Preparing screen request · mic off"
            },
        );
        // Hide the editable launcher, leaving only non-activating status/
        // stop controls. No automatic refocus at completion.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        for id in [START, TALK, RESET, DEMO, MIC_SETTINGS] {
            enable_child(self.hwnd, id, false);
        }
        let stop = self.stop.clone();
        let mic_stop = self.mic_stop.clone();
        let tx = self.tx.clone();
        unsafe {
            SetTimer(Some(self.hwnd), TIMER, 40, None);
        }
        self.worker = Some(
            thread::Builder::new()
                .name("freefall-windows-session".into())
                .spawn(move || {
                    // Guard against a panic leaving the UI falsely recording forever.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_task(args, talk, stop, mic_stop, &tx)
                    }))
                    .unwrap_or_else(|_| Err("Freefall's session worker failed".into()));
                    let _ = tx.send(WorkerEvent::Finished(result));
                })
                .map_err(|e| {
                    self.hud.hide();
                    for id in [START, TALK, RESET, DEMO, MIC_SETTINGS] {
                        enable_child(self.hwnd, id, true);
                    }
                    unsafe {
                        let _ = ShowWindow(self.hwnd, SW_SHOW);
                    }
                    format!("Cannot start Freefall's session worker: {e}")
                })?,
        );
        Ok(())
    }

    /// Temporarily reuse the native launcher as a dedicated approval screen.
    /// It is modeless: the independent Stop control continues to work while
    /// the worker waits for this one response. The model is not running yet.
    fn show_consent(&mut self, question: &str, answer: mpsc::SyncSender<bool>) {
        if self.stop.load(Ordering::Acquire) || self.pending_consent.is_some() {
            let _ = answer.send(false);
            return;
        }
        self.pending_consent = Some(answer);
        for id in [
            REQUEST,
            MODE_SELECT,
            PRIVATE,
            RESET,
            DEMO,
            MIC_SETTINGS,
            203,
            204,
            205,
            206,
            207,
            208,
        ] {
            if let Some(h) = child_handle(self.hwnd, id) {
                unsafe {
                    let _ = ShowWindow(h, SW_HIDE);
                }
            }
        }
        set_child_text(self.hwnd, 201, "Allow this Freefall session?");
        set_child_text(
            self.hwnd,
            202,
            "Review the capture scope and recipients. Deny is the safe default.",
        );
        set_child_text(self.hwnd, REPORT, question);
        set_child_text(self.hwnd, START, "Allow session");
        set_child_text(self.hwnd, TALK, "Deny");
        for id in [START, TALK] {
            enable_child(self.hwnd, id, true);
        }
        self.layout_consent();
        self.apply_phase(Phase::Waiting, "Waiting for your sharing approval");
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
            if let Some(deny) = child_handle(self.hwnd, TALK) {
                let _ = SetFocus(Some(deny));
            }
        }
    }

    fn layout_consent(&self) {
        let d = dpi(self.hwnd);
        let px = |n| hud::scale(n, d);
        for (id, x, y, w, h) in [
            (REPORT, 18, 65, 544, 330),
            (START, 18, 412, 150, 40),
            (TALK, 180, 412, 125, 40),
        ] {
            if let Some(ctrl) = child_handle(self.hwnd, id) {
                unsafe {
                    let _ = MoveWindow(ctrl, px(x), px(y), px(w), px(h), true);
                }
            }
        }
    }

    fn answer_consent(&mut self, allow: bool) {
        if let Some(answer) = self.pending_consent.take() {
            // Must hide the approval window before letting the worker capture.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            set_child_text(self.hwnd, 201, "Ask Freefall");
            set_child_text(self.hwnd, 202, "Type a request, or Talk using your Windows microphone.");
            set_child_text(self.hwnd, START, "Start request");
            set_child_text(self.hwnd, TALK, "Talk");
            set_child_text(self.hwnd, REPORT, &self.report);
            for id in [
                REQUEST,
                MODE_SELECT,
                PRIVATE,
                RESET,
                DEMO,
                MIC_SETTINGS,
                203,
                204,
                205,
                206,
                207,
                208,
            ] {
                if let Some(h) = child_handle(self.hwnd, id) {
                    unsafe {
                        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                    }
                }
            }
            layout_launcher(self);
            for id in [START, TALK] {
                enable_child(self.hwnd, id, false);
            }
            let _ = answer.send(allow && !self.stop.load(Ordering::Acquire));
        }
    }

    fn request_stop(&mut self) {
        if self.worker.is_none() {
            self.open();
            return;
        }
        self.stop.store(true, Ordering::Release);
        self.answer_consent(false);
        self.mic_stop.store(true, Ordering::Release);
        monitor::request_stop();
        self.hud.clear_point();
        self.hud.clear_caption();
        self.caption_until = None;
        self.point_until = None;
        let _ = self.hud.controls(false, true);
        self.apply_phase(Phase::Stopping, "Stopping execution and microphone");
    }

    fn finish_voice(&mut self) {
        if self.worker.is_some() && self.mic_active {
            self.mic_stop.store(true, Ordering::Release);
            self.apply_phase(Phase::Thinking, "Finishing recording · waiting for response");
        }
    }

    fn open(&mut self) {
        if self.worker.is_some() {
            return;
        }
        self.hud.hide();
        self.demo = false;
        unsafe {
            SetTimer(Some(self.hwnd), TIMER, 250, None);
        }
        // This is the explicit Open action the user clicked on the HUD.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
    }

    fn demo(&mut self) -> Result<(), String> {
        if self.worker.is_some() {
            return Err("Finish the running task first".into());
        }
        self.demo = true;
        unsafe {
            SetTimer(Some(self.hwnd), TIMER, 40, None);
        }
        self.hud.controls(false, false)?;
        self.hud.show()?;
        self.hud.set_phase(Phase::Demo, "Preview of a Guide marker and caption");
        let work = self.hud.work();
        self.hud
            .point((work.x + work.width / 2) as f64, (work.y + work.height / 2) as f64)?;
        self.point_until = Some(Instant::now() + Duration::from_secs(4));
        self.hud.say("This is how Freefall points to a target without moving your mouse. This is a local demo; no screen or audio is shared.")?;
        self.caption_until = Some(Instant::now() + Duration::from_secs(10));
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        Ok(())
    }

    fn reset_consent(&mut self) {
        if self.worker.is_some() {
            return;
        }
        if message(
            Some(self.hwnd),
            "Reset sharing approvals",
            "Forget previously approved screen-sharing recipients? Freefall will ask before sending another frame.",
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
        ) != IDYES
        {
            return;
        }
        let result = freefall_client_core::consent::default_path()
            .ok_or_else(|| "Could not find Freefall's settings folder".to_string())
            .and_then(|path| {
                std::fs::remove_file(path)
                    .or_else(|e| {
                        if e.kind() == std::io::ErrorKind::NotFound {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })
                    .map_err(|e| e.to_string())
            });
        match result {
            Ok(()) => {
                self.append_report("Sharing approvals reset. Freefall will ask again before sending your screen.")
            }
            Err(e) => self.append_report(&format!("Could not reset approvals: {e}")),
        }
    }

    fn tick(&mut self) {
        // A stalled/failed capture does not keep a stale "screen active"
        // indicator. The Windows runner sends a static-frame heartbeat at 1s.
        if self.screen_active
            && self
                .last_frame
                .is_some_and(|t| t.elapsed() > Duration::from_millis(2500))
        {
            self.screen_active = false;
            self.apply_phase(self.phase, "Waiting for a fresh frame");
            self.hud.clear_point();
            self.point_until = None;
        }
        if self.point_until.is_some_and(|deadline| Instant::now() >= deadline) {
            self.hud.clear_point();
            self.point_until = None;
        }
        if self.caption_until.is_some_and(|deadline| Instant::now() >= deadline) {
            self.hud.clear_caption();
            self.caption_until = None;
        }
        while let Ok(event) = self.rx.try_recv() {
            match event {
                WorkerEvent::Consent { question, answer } => self.show_consent(&question, answer),
                WorkerEvent::Output(line) => {
                    self.stop_ack |= line.starts_with("stopped:");
                    self.append_report(&line);
                }
                WorkerEvent::Finished(result) => {
                    self.answer_consent(false);
                    if let Some(worker) = self.worker.take() {
                        let _ = worker.join();
                    }
                    self.hud.clear_point();
                    self.point_until = None;
                    self.mic_active = false;
                    self.screen_active = false;
                    self.last_frame = None;
                    let phase = if self.stop.load(Ordering::Acquire) || self.stop_ack {
                        Phase::Stopped
                    } else if result.is_ok() {
                        Phase::Done
                    } else {
                        Phase::Error
                    };
                    if let Err(e) = result {
                        self.append_report(&format!("Error: {e}"));
                        self.caption = bounded(&e, 1_000);
                    }
                    self.hud
                        .set_phase(phase, "Screen and microphone off · Open for details");
                    if phase != Phase::Stopped && !self.caption.is_empty() {
                        let _ = self.hud.say(&self.caption);
                        self.caption_until = Some(Instant::now() + Duration::from_secs(12));
                    }
                    self.phase = phase;
                    unsafe {
                        SetTimer(Some(self.hwnd), TIMER, 250, None);
                    }
                    let _ = self.hud.controls(false, false);
                    for id in [START, TALK, RESET, DEMO, MIC_SETTINGS] {
                        enable_child(self.hwnd, id, true);
                    }
                    if self.closing {
                        unsafe {
                            PostQuitMessage(0);
                        }
                    }
                }
                // Anything received after a local Stop cannot resurrect a UI
                // label, annotation or a recording indicator.
                _ if self.stop.load(Ordering::Acquire) => {}
                WorkerEvent::Phase(phase, detail) => self.apply_phase(phase, &detail),
                WorkerEvent::Caption(text) => {
                    self.caption = text.clone();
                    self.append_report(&text);
                    if self.hud.say(&text).is_ok() {
                        self.caption_until = Some(Instant::now() + Duration::from_secs(10));
                    }
                }
                WorkerEvent::Point(x, y) => {
                    if self.hud.point(x, y).is_ok() {
                        self.point_until = Some(Instant::now() + Duration::from_secs(3));
                    }
                }
                WorkerEvent::CaptureSent => {
                    self.last_frame = Some(Instant::now());
                    if !self.screen_active {
                        self.screen_active = true;
                        self.apply_phase(self.phase, "");
                    }
                }
                WorkerEvent::Mic(active) => {
                    self.mic_active = active;
                    let _ = self.hud.controls(active, true);
                    if active {
                        self.apply_phase(Phase::Listening, "Microphone active · Finish speech");
                    } else {
                        self.apply_phase(Phase::Thinking, "Microphone off · waiting for response");
                    }
                }
            }
        }
    }

    fn close(&mut self) {
        if self.worker.is_some() {
            self.closing = true;
            self.request_stop();
        } else {
            unsafe {
                PostQuitMessage(0);
            }
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if !self.font.0.is_null() {
            unsafe {
                let _ = DeleteObject(self.font.into());
            }
        }
    }
}

fn make_child(parent: HWND, class: PCWSTR, title: PCWSTR, style: u32, id: i32) -> Result<HWND, String> {
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            title,
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
            0,
            0,
            1,
            1,
            Some(parent),
            Some(HMENU(id as isize as *mut _)),
            None,
            None,
        )
        .map_err(win_err)
    }
}

fn launcher_controls(hwnd: HWND) -> Result<(), String> {
    let label = |id, title| make_child(hwnd, w!("STATIC"), title, 0, id);
    let button = |id, title| make_child(hwnd, w!("BUTTON"), title, WS_TABSTOP.0 | BS_PUSHBUTTON as u32, id);
    label(201, w!("Ask Freefall"))?;
    label(202, w!("Type a request, or Talk using your Windows microphone."))?;
    make_child(
        hwnd,
        w!("EDIT"),
        w!(""),
        WS_TABSTOP.0 | WS_BORDER.0 | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | WS_VSCROLL.0,
        REQUEST,
    )?;
    label(203, w!("Control mode"))?;
    let combo = make_child(
        hwnd,
        w!("COMBOBOX"),
        w!(""),
        WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0,
        MODE_SELECT,
    )?;
    for (name, _) in hud::MODES {
        let name = wide(name);
        // SAFETY: COMBOBOX copies the string synchronously.
        unsafe {
            SendMessageW(combo, CB_ADDSTRING, None, Some(LPARAM(name.as_ptr() as isize)));
        }
    }
    unsafe {
        SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(0)), None);
    }
    label(204, w!("Private app (optional .exe name; required for Background)"))?;
    make_child(
        hwnd,
        w!("EDIT"),
        w!(""),
        WS_TABSTOP.0 | WS_BORDER.0 | ES_AUTOHSCROLL as u32,
        PRIVATE,
    )?;
    button(START, w!("Start request"))?;
    button(TALK, w!("Talk"))?;
    button(DEMO, w!("Preview HUD"))?;
    button(RESET, w!("Reset sharing approvals"))?;
    label(205, w!("Windows permissions"))?;
    button(MIC_SETTINGS, w!("Microphone settings"))?;
    label(
        206,
        w!(
            "No administrator access needed. Screen sharing requires consent. For voice: Privacy & security > Microphone > Allow desktop apps. Esc twice or Stop cancels. Guide never clicks; Background stays in the chosen app."
        ),
    )?;
    label(207, w!("Result and diagnostics (local only)"))?;
    make_child(
        hwnd,
        w!("EDIT"),
        w!(""),
        WS_BORDER.0 | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | ES_READONLY as u32 | WS_VSCROLL.0 | WS_TABSTOP.0,
        REPORT,
    )?;
    label(
        208,
        w!("Drive is not enabled in this Windows build. Model settings are shared with the local Freefall brain."),
    )?;
    Ok(())
}

fn layout_launcher(app: &mut App) {
    let d = dpi(app.hwnd);
    let px = |n| hud::scale(n, d);
    let slots = [
        (201, 18, 12, 546, 24),
        (202, 18, 36, 546, 22),
        (REQUEST, 18, 58, 544, 62),
        (203, 18, 130, 165, 20),
        (MODE_SELECT, 185, 127, 377, 132),
        (204, 18, 160, 544, 20),
        (PRIVATE, 18, 181, 544, 28),
        (START, 18, 222, 142, 32),
        (TALK, 168, 222, 84, 32),
        (DEMO, 260, 222, 122, 32),
        (RESET, 390, 222, 172, 32),
        (205, 18, 268, 360, 20),
        (MIC_SETTINGS, 407, 263, 155, 26),
        (206, 18, 289, 544, 52),
        (207, 18, 348, 544, 20),
        (REPORT, 18, 370, 544, 80),
        (208, 18, 458, 544, 30),
    ];
    let new_font = font(d, 13, 400);
    for (id, x, y, w, h) in slots {
        if let Some(control) = child_handle(app.hwnd, id) {
            unsafe {
                let _ = MoveWindow(control, px(x), px(y), px(w), px(h), true);
                SendMessageW(control, WM_SETFONT, Some(WPARAM(new_font.0 as usize)), Some(LPARAM(1)));
            }
        }
    }
    if !app.font.0.is_null() {
        unsafe {
            let _ = DeleteObject(app.font.into());
        }
    }
    app.font = new_font;
}

extern "system" fn launcher_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND if ((wp.0 >> 16) & 0xffff) as u32 == BN_CLICKED => {
            let id = (wp.0 & 0xffff) as i32;
            APP.with(|slot| {
                if let Ok(mut slot) = slot.try_borrow_mut()
                    && let Some(app) = slot.as_mut()
                {
                    let result = match id {
                        START if app.pending_consent.is_some() => {
                            app.answer_consent(true);
                            Ok(())
                        }
                        TALK if app.pending_consent.is_some() => {
                            app.answer_consent(false);
                            Ok(())
                        }
                        START => app.new_task(false),
                        TALK => app.new_task(true),
                        RESET => {
                            app.reset_consent();
                            Ok(())
                        }
                        DEMO => app.demo(),
                        MIC_SETTINGS => std::process::Command::new("explorer.exe")
                            .arg("ms-settings:privacy-microphone")
                            .spawn()
                            .map(|_| ())
                            .map_err(|e| format!("Open Settings > Privacy & security > Microphone manually: {e}")),
                        _ => Ok(()),
                    };
                    if let Err(e) = result {
                        app.append_report(&e);
                    }
                }
            });
            LRESULT(0)
        }
        ACTION_MESSAGE => {
            APP.with(|slot| {
                if let Ok(mut s) = slot.try_borrow_mut()
                    && let Some(app) = s.as_mut()
                {
                    match wp.0 {
                        ACTION_STOP => app.request_stop(),
                        ACTION_MIC => app.finish_voice(),
                        ACTION_OPEN => app.open(),
                        _ => {}
                    }
                }
            });
            LRESULT(0)
        }
        WM_TIMER => {
            APP.with(|slot| {
                if let Ok(mut s) = slot.try_borrow_mut()
                    && let Some(app) = s.as_mut()
                {
                    app.tick();
                }
            });
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // SAFETY: Windows' suggested rect is valid during this message.
            let r = unsafe { *(lp.0 as *const RECT) };
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )
            };
            APP.with(|slot| {
                if let Ok(mut s) = slot.try_borrow_mut()
                    && let Some(app) = s.as_mut()
                {
                    layout_launcher(app);
                    if app.pending_consent.is_some() {
                        app.layout_consent();
                    }
                }
            });
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            APP.with(|slot| {
                if let Ok(s) = slot.try_borrow()
                    && let Some(app) = s.as_ref()
                {
                    app.hud.clear_point();
                    app.hud.clear_caption();
                    if app.worker.is_some() || app.demo {
                        let _ = app.hud.reflow();
                    }
                }
            });
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_CLOSE => {
            APP.with(|slot| {
                if let Ok(mut s) = slot.try_borrow_mut()
                    && let Some(app) = s.as_mut()
                {
                    app.close();
                }
            });
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// GUI smoke path: actual Windows calls, no provider, screen capture or input.
/// The desktop tests add the underlay click-through/takeover check.
fn self_test() -> Result<(), String> {
    let mut before = POINT::default();
    let mut after = POINT::default();
    let foreground;
    unsafe {
        GetCursorPos(&mut before).map_err(win_err)?;
        foreground = GetForegroundWindow();
    }
    let hud = HudWindows::new()?;
    hud.show()?;
    hud.set_phase(Phase::Demo, "Native smoke test");
    unsafe {
        GetCursorPos(&mut after).map_err(win_err)?;
        if before != after || foreground != GetForegroundWindow() {
            return Err("Showing HUD changed the user pointer or foreground window".into());
        }
        for h in [
            hud.status_hwnd(),
            hud.button_hwnd(),
            hud.point_hwnd(),
            hud.caption_hwnd(),
        ] {
            let style = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            if style & WS_EX_NOACTIVATE.0 == 0 {
                return Err("HUD unexpectedly activates".into());
            }
            let mut value = 0;
            GetWindowDisplayAffinity(h, &mut value).map_err(win_err)?;
            if value != WDA_EXCLUDEFROMCAPTURE.0 {
                return Err("HUD is not excluded from capture".into());
            }
        }
        if GetWindowLongPtrW(hud.status_hwnd(), GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 == 0 {
            return Err("HUD status intercepts input".into());
        }
    }
    hud.hide();
    Ok(())
}

pub fn main() -> Result<(), String> {
    // Before any native HWND exists. win::init repeats this safely on a
    // task worker and initializes that worker's COM apartment.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let mut args = std::env::args().skip(1);
    let mut brain = None;
    let mut demo = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--demo" => demo = true,
            "--self-test" => return self_test(),
            "--brain" => brain = Some(args.next().ok_or("--brain needs a URL")?),
            _ => {
                return Err(format!(
                    "Unknown GUI option {arg}. Use --demo, --self-test or --brain URL."
                ));
            }
        }
    }
    register(
        LAUNCHER_CLASS,
        Some(launcher_wndproc),
        HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
    )?;
    let work = cursor_work_area()?;
    let instance = unsafe { GetModuleHandleW(None) }.map_err(win_err)?;
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED,
            LAUNCHER_CLASS,
            w!("Freefall"),
            style,
            work.x + 20,
            work.y + 20,
            LAUNCHER_WIDTH,
            LAUNCHER_HEIGHT,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(win_err)?;
    MAIN_WINDOW.with(|w| w.set(hwnd));
    // The launcher is normally hidden while capturing. Excluding it too
    // makes opening/closing it during a capture failure harmless.
    // GetWindowDisplayAffinity requires a layered window. Alpha 255 leaves
    // the normal native controls opaque and lets us verify exclusion.
    unsafe {
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA).map_err(win_err)?;
    }
    excluded(hwnd)?;
    launcher_controls(hwnd)?;
    let mut app = App::new(hwnd, brain)?;
    layout_launcher(&mut app);
    let dp = dpi(hwnd);
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: hud::scale(LAUNCHER_WIDTH, dp),
        bottom: hud::scale(LAUNCHER_HEIGHT, dp),
    };
    unsafe {
        AdjustWindowRectExForDpi(&mut rect, style, false, WS_EX_LAYERED, dp).map_err(win_err)?;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        SetWindowPos(
            hwnd,
            None,
            work.x + (work.width - width).max(0) / 2,
            work.y + (work.height - height).max(0) / 2,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .map_err(win_err)?;
    }
    let icon = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.join("Freefall.ico")));
    let mut icon_handle = HICON::default();
    if let Some(icon) = icon.filter(|p| p.is_file()) {
        let name = wide(&icon.to_string_lossy());
        if let Ok(handle) = unsafe {
            LoadImageW(
                None,
                PCWSTR(name.as_ptr()),
                IMAGE_ICON,
                0,
                0,
                LR_LOADFROMFILE | LR_DEFAULTSIZE,
            )
        } {
            icon_handle = HICON(handle.0);
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(handle.0 as isize)),
                );
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(handle.0 as isize)),
                );
            }
        }
    }
    APP.with(|slot| *slot.borrow_mut() = Some(app));
    unsafe {
        SetTimer(Some(hwnd), TIMER, 250, None);
    }
    if demo {
        APP.with(|slot| slot.borrow_mut().as_mut().expect("launcher").demo())?;
    } else {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
    }
    let mut msg = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
        if result <= 0 {
            break;
        }
        // The native keyboard navigation of editable controls remains normal.
        // IsDialogMessage only on our launcher, never a global keyboard hook.
        if !unsafe { IsDialogMessageW(hwnd, &msg).as_bool() } {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER);
    }
    APP.with(|slot| {
        slot.borrow_mut().take();
    });
    MAIN_WINDOW.with(|w| w.set(HWND::default()));
    unsafe {
        let _ = DestroyWindow(hwnd);
        if !icon_handle.0.is_null() {
            let _ = DestroyIcon(icon_handle);
        }
    }
    Ok(())
}
