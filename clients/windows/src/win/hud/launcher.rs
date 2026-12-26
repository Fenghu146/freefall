//! Native request launcher, task lifecycle and the UI event pump. The
//! companion itself and its paint code live in overlay.rs.
use super::locale::{self, tr};
use super::native::*;
use super::overlay::HudWindows;
use super::task::{WorkerEvent, run_task};
use super::{ACTION_MESSAGE, ACTION_MIC, ACTION_OPEN, ACTION_STOP, MAIN_WINDOW};
use super::{preferences, theme};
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
const LANGUAGE: i32 = 110;
const INSTRUCTIONS: i32 = 111;
const EDITOR: i32 = 112;
const SAVE: i32 = 113;
const BACK: i32 = 114;
const LAUNCHER_WIDTH: i32 = 580;
const LAUNCHER_HEIGHT: i32 = 510;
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
    heading: HFONT,
    prefs: Option<Receiver<Result<preferences::Preferences, String>>>,
    editing: bool,
    saving: bool,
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
            heading: HFONT::default(),
            prefs: None,
            editing: false,
            saving: false,
            demo: false,
        })
    }

    fn apply_phase(&mut self, phase: Phase, detail: &str) {
        self.phase = phase;
        // Only device state and successful client capture can set these
        // indicators. Provider text is never used as permission state.
        let screen = if self.screen_active {
            tr("Screen active", "屏幕共享中")
        } else {
            tr("Screen pending", "等待画面")
        };
        let mic = if self.mic_active {
            tr("Mic active", "录音中")
        } else {
            tr("Mic off", "麦克风已关闭")
        };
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
            if let Some(report) = child_handle(self.hwnd, REPORT) {
                unsafe {
                    let end = GetWindowTextLengthW(report).max(0);
                    SendMessageW(report, 0x00b1, Some(WPARAM(end as usize)), Some(LPARAM(end as isize))); // EM_SETSEL
                    SendMessageW(report, 0x00b7, None, None); // EM_SCROLLCARET
                }
            }
        }
    }

    fn new_task(&mut self, talk: bool) -> Result<(), String> {
        if self.worker.is_some() || self.editing {
            return Err(tr("A Freefall session is still running", "已有任务正在运行").into());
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
            Some(name) => format!("{} {name}", tr("Private", "仅共享")),
            None => tr("Primary display", "主屏幕").into(),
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
                tr("Preparing voice · mic not yet recording", "准备语音请求 · 尚未录音")
            } else {
                tr("Preparing screen request · mic off", "准备文字请求")
            },
        );
        // Hide the editable launcher, leaving only non-activating status/
        // stop controls. No automatic refocus at completion.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        for id in [START, TALK, RESET, DEMO, MIC_SETTINGS, LANGUAGE, INSTRUCTIONS] {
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
                    .unwrap_or_else(|_| Err(tr("Freefall's session worker failed", "任务处理异常").into()));
                    let _ = tx.send(WorkerEvent::Finished(result));
                })
                .map_err(|e| {
                    self.hud.hide();
                    for id in [START, TALK, RESET, DEMO, MIC_SETTINGS, LANGUAGE, INSTRUCTIONS] {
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
        for id in SECONDARY {
            if let Some(h) = child_handle(self.hwnd, id) {
                unsafe {
                    let _ = ShowWindow(h, SW_HIDE);
                }
            }
        }
        set_child_text(self.hwnd, 201, tr("Allow this Freefall session?", "允许本次共享吗？"));
        set_child_text(
            self.hwnd,
            202,
            tr(
                "Review the capture scope and recipients. Deny is the safe default.",
                "请核对共享范围和接收方。默认选择“拒绝”。",
            ),
        );
        set_child_text(self.hwnd, REPORT, question);
        set_child_text(self.hwnd, START, tr("Allow session", "允许共享"));
        set_child_text(self.hwnd, TALK, tr("Deny", "拒绝"));
        for id in [START, TALK] {
            enable_child(self.hwnd, id, true);
        }
        self.layout_consent();
        self.apply_phase(
            Phase::Waiting,
            tr("Waiting for your sharing approval", "请确认共享范围"),
        );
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
            (REPORT, 24, 92, 532, 324),
            (START, 24, 436, 162, 44),
            (TALK, 198, 436, 136, 44),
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
            labels(self.hwnd);
            set_child_text(self.hwnd, REPORT, &self.report);
            for id in SECONDARY {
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
        self.apply_phase(
            Phase::Stopping,
            tr("Stopping execution and microphone", "正在停止任务并关闭麦克风"),
        );
    }

    fn finish_voice(&mut self) {
        if self.worker.is_some() && self.mic_active {
            self.mic_stop.store(true, Ordering::Release);
            self.apply_phase(
                Phase::Thinking,
                tr("Finishing recording · waiting for response", "录音结束 · 等待回复"),
            );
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
            return Err(tr("Finish the running task first", "请先结束当前任务").into());
        }
        self.demo = true;
        unsafe {
            SetTimer(Some(self.hwnd), TIMER, 40, None);
        }
        self.hud.controls(false, false)?;
        self.hud.show()?;
        self.hud.set_phase(
            Phase::Demo,
            tr("Preview of a Guide marker and caption", "引导模式 · 标记位置并显示说明"),
        );
        let work = self.hud.work();
        self.hud
            .point((work.x + work.width / 2) as f64, (work.y + work.height / 2) as f64)?;
        self.point_until = Some(Instant::now() + Duration::from_secs(4));
        self.hud.say(tr("This is how Freefall points to a target without moving your mouse. This is a local demo; no screen or audio is shared.","圆环会标出目标位置，鼠标仍由你控制。本次演示不截屏、不录音。点击顶部“打开”返回。"))?;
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
            tr("Reset sharing approvals", "重置共享授权"),
            tr(
                "Forget previously approved screen-sharing recipients? Freefall will ask before sending another frame.",
                "清除已授权的接收方？下次共享屏幕前，Freefall 会重新询问。",
            ),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
        ) != IDYES
        {
            return;
        }
        let result = freefall_client_core::consent::default_path()
            .ok_or_else(|| tr("Could not find Freefall's settings folder", "找不到 Freefall 设置目录").to_string())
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
            Ok(()) => self.append_report(tr(
                "Sharing approvals reset. Freefall will ask again before sending your screen.",
                "已重置授权，下次共享前将重新询问。",
            )),
            Err(e) => self.append_report(&format!("Could not reset approvals: {e}")),
        }
    }

    fn tick(&mut self) {
        self.poll_preferences();
        // A stalled/failed capture does not keep a stale "screen active"
        // indicator. The Windows runner sends a static-frame heartbeat at 1s.
        if self.screen_active
            && self
                .last_frame
                .is_some_and(|t| t.elapsed() > Duration::from_millis(2500))
        {
            self.screen_active = false;
            self.apply_phase(self.phase, tr("Waiting for a fresh frame", "正在等待最新画面"));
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
                        self.append_report(&format!("{}　{}", tr("Error", "错误"), locale::error(&e)));
                        self.caption = bounded(locale::error(&e), 1_000);
                    }
                    self.hud.set_phase(
                        phase,
                        tr(
                            "Screen and microphone off · Open for details",
                            "已停止共享和录音 · 打开查看详情",
                        ),
                    );
                    if phase != Phase::Stopped && !self.caption.is_empty() {
                        let _ = self.hud.say(&self.caption);
                        self.caption_until = Some(Instant::now() + Duration::from_secs(12));
                    }
                    self.phase = phase;
                    unsafe {
                        SetTimer(Some(self.hwnd), TIMER, 250, None);
                    }
                    let _ = self.hud.controls(false, false);
                    for id in [START, TALK, RESET, DEMO, MIC_SETTINGS, LANGUAGE, INSTRUCTIONS] {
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
                        self.apply_phase(
                            Phase::Listening,
                            tr("Microphone active · Finish speech", "录音中 · 说完请点“结束录音”"),
                        );
                    } else {
                        self.apply_phase(
                            Phase::Thinking,
                            tr("Microphone off · waiting for response", "录音结束 · 等待回复"),
                        );
                    }
                }
            }
        }
    }

    fn layout_preferences(&self) {
        let px = |n| hud::scale(n, dpi(self.hwnd));
        if let Some(h) = child_handle(self.hwnd, 202) {
            unsafe {
                let _ = MoveWindow(h, px(24), px(59), px(532), px(62), true);
            }
        }
        if let Some(h) = child_handle(self.hwnd, 208) {
            unsafe {
                let _ = MoveWindow(h, px(24), px(370), px(532), px(52), true);
            }
        }
    }
    fn preferences_view(&mut self, show: bool) {
        self.editing = show;
        for id in SECONDARY.into_iter().chain([START, TALK]) {
            visible(self.hwnd, id, !show || id == 208);
        }
        for id in [EDITOR, SAVE, BACK] {
            visible(self.hwnd, id, show);
        }
        if show {
            set_child_text(self.hwnd, 201, tr("Custom instructions", "自定义指令"));
            set_child_text(
                self.hwnd,
                202,
                tr(
                    "One preference per line. Enabled instructions are shared with the planner on every task. Never include secrets. Up to 10 lines, 300 characters each, 1,500 total.",
                    "每行写一条偏好，例如“请用简体中文回答”。启用后，每次任务都会将这些内容发送给规划模型，请勿填写密码或密钥。最多 10 行，每行 300 字，共 1,500 字。",
                ),
            );
            set_child_text(self.hwnd, 208, tr("Reading local settings…", "正在读取本地设置…"));
            self.layout_preferences();
        } else {
            set_child_text(self.hwnd, EDITOR, "");
            labels(self.hwnd);
            layout_launcher(self);
            unsafe {
                let _ = SetFocus(child_handle(self.hwnd, REQUEST));
            }
        }
    }

    fn change_preferences(&mut self, save: bool) -> Result<(), String> {
        let content = save.then(|| child_text(self.hwnd, EDITOR));
        if content.as_ref().is_some_and(|s| s.trim().is_empty())
            && message(
                Some(self.hwnd),
                tr("Clear instructions", "清空指令"),
                tr("Remove all saved instructions?", "确定删除全部已保存的自定义指令吗？"),
                MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
            ) != IDYES
        {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("freefall-instructions".into())
            .spawn(move || {
                let _ = tx.send(preferences::instructions(content));
            })
            .map_err(|e| e.to_string())?;
        self.saving = save;
        self.prefs = Some(rx);
        if !save {
            self.preferences_view(true);
        } else {
            set_child_text(self.hwnd, 208, tr("Saving…", "正在保存…"));
        }
        for id in [EDITOR, SAVE, BACK] {
            enable_child(self.hwnd, id, false);
        }
        Ok(())
    }

    fn poll_preferences(&mut self) {
        let Some(rx) = &self.prefs else { return };
        let result = match rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => Err(tr("Settings worker stopped.", "设置进程已退出。").into()),
        };
        self.prefs = None;
        let saving = self.saving;
        for id in [EDITOR, SAVE, BACK] {
            enable_child(self.hwnd, id, true);
        }
        match result {
            Ok(p) if saving => {
                self.preferences_view(false);
                self.append_report(if p.enabled {
                    tr(
                        "Instructions saved for your next task.",
                        "自定义指令已保存，下次任务生效。",
                    )
                } else {
                    tr(
                        "Saved. Instructions are disabled in configuration.",
                        "已保存。当前配置已禁用自定义指令。",
                    )
                });
            }
            Ok(p) => {
                set_child_text(self.hwnd, EDITOR, &p.text);
                set_child_text(
                    self.hwnd,
                    208,
                    if p.enabled {
                        tr(
                            "Saved on this PC. Blank lines are ignored.",
                            "保存在本机，保存时将忽略空行。",
                        )
                    } else {
                        tr(
                            "Disabled in configuration. Changes will only be saved locally.",
                            "配置已禁用指令，修改仅保存在本机。",
                        )
                    },
                );
                unsafe {
                    let _ = SetFocus(child_handle(self.hwnd, EDITOR));
                }
            }
            Err(e) => {
                if !saving {
                    enable_child(self.hwnd, EDITOR, false);
                    enable_child(self.hwnd, SAVE, false);
                }
                set_child_text(self.hwnd, 208, &e);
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
        if !self.heading.0.is_null() {
            unsafe {
                let _ = DeleteObject(self.heading.into());
            }
        }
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

const SECONDARY: [i32; 14] = [
    REQUEST,
    MODE_SELECT,
    PRIVATE,
    RESET,
    DEMO,
    MIC_SETTINGS,
    LANGUAGE,
    INSTRUCTIONS,
    203,
    204,
    205,
    206,
    207,
    208,
];

fn labels(hwnd: HWND) {
    for (id, en, cn) in [
        (201, "Ask Freefall", "交给 Freefall"),
        (
            202,
            "Type a task or use your microphone.",
            "输入任务，或用语音告诉我你想做什么。",
        ),
        (203, "Mode", "操作模式"),
        (
            204,
            "Share one app · .exe name (optional)",
            "限定应用 · 可选填程序名，如 notepad.exe",
        ),
        (START, "Start task", "开始任务"),
        (TALK, "Talk", "语音"),
        (DEMO, "Local demo", "本地演示"),
        (RESET, "Reset approvals", "重置共享授权"),
        (205, "Privacy & control", "隐私与控制"),
        (MIC_SETTINGS, "Microphone", "麦克风设置"),
        (
            206,
            "Blank app shares the primary screen. Background requires an app. Stop with Esc twice or the Stop button. Drive is disabled.",
            "留空将共享整个主屏幕。后台操作必须指定应用。连按两次 Esc 或点击“停止”可结束任务。此版本未开放全局控制。",
        ),
        (207, "Activity", "任务记录"),
        (
            208,
            "Local demo runs without screen capture, microphone or a model.",
            "本地演示无需模型，不截屏、不录音。",
        ),
        (LANGUAGE, "简体中文", "English"),
        (INSTRUCTIONS, "Instructions", "自定义指令"),
        (SAVE, "Save", "保存指令"),
        (BACK, "Cancel", "取消"),
    ] {
        set_child_text(hwnd, id, tr(en, cn));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Ok(Some(model)) = crate::brain::portable_model(&exe)
    {
        set_child_text(hwnd, 208, &format!("{}  {model}", tr("Gateway model", "网关模型")));
    }
    if let Some(combo) = child_handle(hwnd, MODE_SELECT) {
        unsafe {
            let current = SendMessageW(combo, CB_GETCURSEL, None, None).0.max(0);
            SendMessageW(combo, CB_RESETCONTENT, None, None);
            for ((en, _), cn) in
                hud::MODES
                    .iter()
                    .zip(["引导 · 标出位置，不点击", "预演 · 仅显示计划", "后台 · 操作指定应用"])
            {
                let item = wide(tr(en, cn));
                SendMessageW(combo, CB_ADDSTRING, None, Some(LPARAM(item.as_ptr() as isize)));
            }
            SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(current as usize)), None);
        }
    }
}

fn launcher_controls(hwnd: HWND) -> Result<(), String> {
    let label = |id| make_child(hwnd, w!("STATIC"), w!(""), 0x80, id); // SS_NOPREFIX
    let button = |id| make_child(hwnd, w!("BUTTON"), w!(""), WS_TABSTOP.0 | BS_OWNERDRAW as u32, id);
    let edit = |id, style| make_child(hwnd, w!("EDIT"), w!(""), WS_TABSTOP.0 | style, id);
    let multi = ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | WS_VSCROLL.0;
    label(201)?;
    label(202)?;
    edit(REQUEST, multi | ES_WANTRETURN as u32)?;
    label(203)?;
    make_child(
        hwnd,
        w!("COMBOBOX"),
        w!(""),
        WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0,
        MODE_SELECT,
    )?;
    label(204)?;
    edit(PRIVATE, ES_AUTOHSCROLL as u32)?;
    for id in [START, TALK, DEMO, INSTRUCTIONS] {
        button(id)?;
    }
    label(205)?;
    label(206)?;
    button(MIC_SETTINGS)?;
    button(RESET)?;
    label(207)?;
    edit(REPORT, multi | ES_READONLY as u32)?;
    label(208)?;
    button(LANGUAGE)?;
    edit(EDITOR, multi | ES_WANTRETURN as u32)?;
    button(SAVE)?;
    button(BACK)?;
    for id in [EDITOR, SAVE, BACK] {
        visible(hwnd, id, false);
    }
    labels(hwnd);
    Ok(())
}

fn visible(hwnd: HWND, id: i32, show: bool) {
    if let Some(child) = child_handle(hwnd, id) {
        unsafe {
            let _ = ShowWindow(child, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }
}

fn layout_launcher(app: &mut App) {
    let d = dpi(app.hwnd);
    let px = |n| hud::scale(n, d);
    let slots = [
        (201, 24, 15, 374, 34),
        (202, 24, 52, 532, 25),
        (LANGUAGE, 446, 18, 110, 30),
        (REQUEST, 24, 86, 532, 70),
        (203, 24, 170, 241, 22),
        (204, 278, 170, 278, 22),
        (MODE_SELECT, 24, 194, 238, 152),
        (PRIVATE, 278, 194, 278, 26),
        (START, 24, 238, 148, 40),
        (TALK, 182, 238, 94, 40),
        (DEMO, 286, 238, 118, 40),
        (INSTRUCTIONS, 414, 238, 142, 40),
        (205, 24, 302, 206, 23),
        (MIC_SETTINGS, 278, 296, 128, 30),
        (RESET, 416, 296, 140, 30),
        (206, 24, 336, 532, 41),
        (207, 24, 383, 532, 22),
        (REPORT, 24, 409, 532, 54),
        (208, 24, 475, 532, 25),
        (EDITOR, 24, 130, 532, 230),
        (SAVE, 24, 430, 152, 42),
        (BACK, 186, 430, 132, 42),
    ];
    let normal = font(d, 14, 400);
    let heading = font(d, 24, 700);
    for (id, x, y, w, h) in slots {
        if let Some(child) = child_handle(app.hwnd, id) {
            let f = if id == 201 { heading } else { normal };
            unsafe {
                let _ = MoveWindow(child, px(x), px(y), px(w), px(h), true);
                SendMessageW(child, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
                if matches!(id, REQUEST | REPORT | PRIVATE | EDITOR) {
                    let margin = px(9) as isize;
                    SendMessageW(child, 0x00d3, Some(WPARAM(3)), Some(LPARAM(margin | (margin << 16)))); // EM_SETMARGINS
                }
            }
        }
    }
    for old in [app.font, app.heading] {
        if !old.0.is_null() {
            unsafe {
                let _ = DeleteObject(old.into());
            }
        }
    }
    app.font = normal;
    app.heading = heading;
    if app.editing {
        app.layout_preferences();
    }
    unsafe {
        let _ = InvalidateRect(Some(app.hwnd), None, true);
    }
}

extern "system" fn launcher_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_DRAWITEM if lp.0 != 0 => {
            // Only native push buttons in this window use owner-draw.
            let item = unsafe { &*(lp.0 as *const windows::Win32::UI::Controls::DRAWITEMSTRUCT) };
            theme::button(item, matches!(item.CtlID as i32, START | SAVE));
            LRESULT(1)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => theme::colors(wp, lp),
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
                        _ if app.pending_consent.is_some() || app.worker.is_some() || app.prefs.is_some() => Ok(()),
                        BACK if app.editing => {
                            app.preferences_view(false);
                            Ok(())
                        }
                        SAVE if app.editing => app.change_preferences(true),
                        _ if app.editing => Ok(()),
                        LANGUAGE => {
                            let saved = locale::toggle();
                            labels(hwnd);
                            layout_launcher(app);
                            saved.map_err(|e| e.to_string())
                        }
                        INSTRUCTIONS => app.change_preferences(false),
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
                        app.append_report(locale::error(&e));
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
    let mut lang = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--demo" => demo = true,
            "--lang" => lang = Some(args.next().ok_or("--lang zh-Hans | en-US")?),
            "--self-test" => return self_test(),
            "--brain" => brain = Some(args.next().ok_or("--brain needs a URL")?),
            _ => {
                return Err(format!(
                    "Unknown GUI option {arg}. Use --demo, --self-test or --brain URL."
                ));
            }
        }
    }
    locale::initialize(lang.as_deref())?;
    register(
        LAUNCHER_CLASS,
        Some(launcher_wndproc),
        HBRUSH((COLOR_BTNFACE.0 + 1) as isize as *mut _),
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
    let icon = std::env::current_exe().ok().and_then(|p| {
        p.parent().map(|dir| {
            if p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Freefall.exe")) {
                dir.join("bin/Freefall.ico")
            } else {
                dir.join("Freefall.ico")
            }
        })
    });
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
            let _ = SetFocus(child_handle(hwnd, REQUEST));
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
