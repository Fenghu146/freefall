//! End to end on a real Windows desktop (the windows-latest runner): the real
//! backends against the Win32 fixture app and the real brain with a scripted
//! fake model. Private mode, background mode: the client reads the fixture's
//! UI Automation tree, the scripted planner types into the Name field and
//! presses the button by element number, and the fixture reports the press.
//! Also: a full-screen frame, and the hooks seeing Esc twice.
//!
//! These inject input and capture the screen, so they only run when
//! FREEFALL_WINDOWS_E2E=1 (CI sets it); elsewhere they return at once. With
//! it set, the Private-mode test needs FREEFALL_PYTHON pointing at a Python
//! with the brain installed, and fails without it rather than skipping.
#![cfg(windows)]

use std::cell::RefCell;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Accessibility, AxAction, Capture, Frame};
use freefall_client_core::privacy::{self, AxNode, CapturePlan, CaptureScope, TargetBinding, WindowInfo};
use freefall_client_core::protocol::{AxElement, BrainEvent, DisplayInfo, Mode};
use freefall_client_core::safety::{Decision, InputArbiter};
use freefall_client_core::transport::WsTransport;
use freefall_client_core::{Client, ClientConfig};
use freefall_windows::{CLIENT_NAME, win};

const SECRET: &str = "fixture-secret-7f3a";

fn enabled() -> bool {
    if std::env::var("FREEFALL_WINDOWS_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: set FREEFALL_WINDOWS_E2E=1 on a Windows desktop you can give to the test");
        return false;
    }
    true
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn lines(child: &mut Child) -> Receiver<String> {
    let (tx, rx) = channel();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// The real brain with the scripted fake model, reading its replies from `script`.
/// Only called once `enabled()`: with FREEFALL_WINDOWS_E2E=1 a missing
/// FREEFALL_PYTHON fails the test, so a CI step without it cannot pass by
/// skipping.
fn brain(script: &PathBuf) -> (Proc, String) {
    let python = std::env::var("FREEFALL_PYTHON")
        .expect("FREEFALL_WINDOWS_E2E=1 needs FREEFALL_PYTHON: a Python with the brain installed");
    let root = repo();
    let data = root.join(".scratch").join("fake-brain-windows");
    std::fs::create_dir_all(&data).unwrap();
    let mut child = Command::new(python)
        .arg(root.join("clients").join("scripts").join("fake_brain.py"))
        .args(["--provider", "fake:scripted", "--data-dir"])
        .arg(&data)
        .current_dir(&root)
        .env("FREEFALL_FAKE_SCRIPT_FILE", script)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start the fake brain");
    let rx = lines(&mut child);
    let line = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("fake brain printed no port");
    let port = line
        .trim()
        .strip_prefix("PORT ")
        .unwrap_or_else(|| panic!("fake brain said {line:?}"))
        .to_string();
    (Proc(child), format!("ws://127.0.0.1:{port}/v1/session"))
}

struct Fixture {
    _proc: Proc,
    pid: u32,
    out: Receiver<String>,
}

fn fixture() -> Fixture {
    let mut child = Command::new(env!("CARGO_BIN_EXE_freefall-fixture"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the fixture");
    let out = lines(&mut child);
    let ready = out.recv_timeout(Duration::from_secs(10)).expect("fixture not ready");
    let pid = ready
        .strip_prefix("ready pid=")
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("{ready:?}"));
    Fixture {
        _proc: Proc(child),
        pid,
        out,
    }
}

/// Records every tree the real backend returns.
struct RecordingAx {
    inner: Box<dyn Accessibility>,
    trees: Rc<RefCell<Vec<Vec<AxNode>>>>,
    reads: Rc<RefCell<Vec<TargetBinding>>>,
}

impl Accessibility for RecordingAx {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.reads.borrow_mut().push(target);
        let t = self.inner.tree(target, region, frame)?;
        self.trees.borrow_mut().push(t.clone());
        Ok(t)
    }
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        self.inner.act(target, element, action)
    }
}

/// Owner, width and height of one captured frame.
type FrameRecord = (Option<TargetBinding>, u32, u32);

/// Records the owner and size of every frame.
struct RecordingCapture {
    inner: Box<dyn Capture>,
    frames: Rc<RefCell<Vec<FrameRecord>>>,
}

impl Capture for RecordingCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        self.inner.displays()
    }
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        self.inner.display_bounds(display)
    }
    fn windows(&self) -> Vec<WindowInfo> {
        self.inner.windows()
    }
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let f = self.inner.grab(display, plan)?;
        assert_eq!(&f.jpeg[..2], &[0xFF, 0xD8], "a JPEG");
        self.frames.borrow_mut().push((f.owner, f.width, f.height));
        Ok(f)
    }
}

/// Actual desktop pointer and foreground HWND, not the model's reported state.
fn desktop_position() -> ([i32; 2], isize) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow};
    let mut point = POINT::default();
    // SAFETY: only reads the system cursor and foreground window.
    unsafe {
        GetCursorPos(&mut point).unwrap();
        ([point.x, point.y], GetForegroundWindow().0 as isize)
    }
}

fn values(nodes: &[AxNode], out: &mut Vec<String>) {
    for n in nodes {
        out.extend(n.value.clone());
        out.extend(n.title.clone());
        out.extend(n.label.clone());
        values(&n.children, out);
    }
}

#[test]
fn private_background_session_types_and_presses_through_ui_automation() {
    if !enabled() {
        return;
    }
    let script = repo().join(".scratch").join("windows-e2e-script.txt");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, "done \"nothing yet\"\n").unwrap();
    let (_brain, url) = brain(&script);
    win::init().unwrap();
    let fx = fixture();

    let deadline = Instant::now() + Duration::from_secs(10);
    let target = loop {
        match win::find_target("freefall-fixture") {
            Ok(t) => break t,
            Err(e) if Instant::now() > deadline => panic!("{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    assert_eq!(target.pid, fx.pid);

    // A Background session: focus-stealing UIA actions are refused (#747);
    // typing (SetValue) and pressing (Invoke) still run.
    let mut b = win::backends(Some(target), true).unwrap();
    let trees = Rc::new(RefCell::new(Vec::new()));
    let reads = Rc::new(RefCell::new(Vec::new()));
    let frames = Rc::new(RefCell::new(Vec::new()));
    b.ax = Box::new(RecordingAx {
        inner: b.ax,
        trees: trees.clone(),
        reads: reads.clone(),
    });
    b.capture = Box::new(RecordingCapture {
        inner: b.capture,
        frames: frames.clone(),
    });

    let mut cfg = ClientConfig::new(CLIENT_NAME);
    cfg.mode = Mode::Background;
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    assert_eq!(cfg.platform.as_deref(), Some("windows"));
    let t = WsTransport::connect(&url, Duration::from_secs(5)).unwrap();
    let mut c = Client::new(cfg, t, b);
    c.start(Duration::from_secs(10)).unwrap();
    assert!(c.capture_once().unwrap(), "first Private-mode frame: {:?}", c.log);

    // Number the elements exactly as the client did, then script the planner.
    let (owner, w, h) = *frames.borrow().last().unwrap();
    assert_eq!(owner, Some(target), "Private-mode frames come from the target only");
    let tree = trees.borrow().last().unwrap().clone();
    let (table, _) = privacy::element_table(&tree, target, [w, h]);
    let field = table
        .iter()
        .find(|e| e.role == "field")
        .unwrap_or_else(|| panic!("no field in {table:?}"));
    let button = table
        .iter()
        .find(|e| e.title.as_deref() == Some("Press me"))
        .unwrap_or_else(|| panic!("no button in {table:?}"));
    assert_eq!(
        table.iter().filter(|e| e.role == "field").count(),
        1,
        "the password field is not listed as a plain field: {table:?}"
    );
    let pw: Vec<_> = table.iter().filter(|e| e.role == "password").collect();
    assert_eq!(pw.len(), 1, "the password field is listed by role: {table:?}");
    assert!(
        pw[0].title.is_none() && pw[0].label.is_none() && pw[0].id.is_none() && pw[0].value.is_none(),
        "the password field is listed by role and frame only: {table:?}"
    );
    std::fs::write(
        &script,
        format!(
            "type #{} \"hello from freefall\"\npress #{}\ndone \"typed and pressed\"\n",
            field.n.unwrap(),
            button.n.unwrap()
        ),
    )
    .unwrap();

    let before = desktop_position();
    c.send_text("fill in the name and press the button").unwrap();
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut last = Instant::now();
    loop {
        assert!(
            Instant::now() < deadline,
            "task did not finish: {:?} {:?}",
            c.results,
            c.log
        );
        if let Some(BrainEvent::TaskUpdated(t)) = c.pump(Duration::from_millis(100)).unwrap()
            && t.state == "done"
        {
            break;
        }
        if last.elapsed() > Duration::from_millis(500) {
            c.capture_once().unwrap();
            last = Instant::now();
        }
    }
    let via: Vec<String> = c
        .results
        .iter()
        .map(|r| r.observed.as_ref().map(|o| o["via"].to_string()).unwrap_or_default())
        .collect();
    assert!(c.results.iter().all(|r| r.ok), "{:?}", c.results);
    assert!(via.iter().any(|v| v.contains("ax-value")), "{via:?}");
    assert!(via.iter().any(|v| v.contains("ax-press")), "{via:?}");
    let pressed = fx
        .out
        .recv_timeout(Duration::from_secs(5))
        .expect("the fixture saw no press");
    assert_eq!(pressed, "pressed name=hello from freefall");
    assert_eq!(
        desktop_position(),
        before,
        "background automation must not move the pointer or change the foreground window"
    );

    // Privacy: the secret never left the client, nothing else was read.
    let mut seen = Vec::new();
    for t in trees.borrow().iter() {
        values(t, &mut seen);
    }
    assert!(
        !seen.iter().any(|v| v.contains(SECRET)),
        "the password field was read: {seen:?}"
    );
    assert!(reads.borrow().iter().all(|r| *r == target));
    assert!(frames.borrow().iter().all(|(o, _, _)| *o == Some(target)));
}

#[test]
fn full_screen_capture_sends_the_primary_display() {
    if !enabled() {
        return;
    }
    // Each step is logged first, so a crash in native code names its call.
    eprintln!("capture e2e: backends");
    win::init().unwrap();
    let mut b = win::backends(None, false).unwrap();
    let bounds = b.capture.display_bounds(1).unwrap();
    eprintln!("capture e2e: display 1 is {bounds:?}, grabbing");
    let plan = privacy::plan_capture(&CaptureScope::FullScreen { display: 1 }, bounds, &[]).unwrap();
    let f = b.capture.grab(1, &plan).unwrap();
    eprintln!("capture e2e: frame {}x{}", f.width, f.height);
    assert_eq!(&f.jpeg[..2], &[0xFF, 0xD8]);
    assert_eq!(f.owner, None);
    assert!(f.width as f64 <= bounds[2] && f.width <= 1920 && f.height > 0);
}

/// Each test runs on a thread of its own, and windows-rs keeps the WinRT
/// factories it has used for the whole process. The COM apartment must
/// outlive the thread that first called win::init: when it did not, the
/// second thread to make a capture backend crashed the whole test process
/// with an access violation.
#[test]
fn the_capture_backend_can_be_made_again_after_its_first_thread_exits() {
    if !enabled() {
        return;
    }
    for _ in 0..2 {
        std::thread::spawn(|| {
            win::init().unwrap();
            win::capture::WinCapture::new(None).map(drop)
        })
        .join()
        .expect("the thread ended")
        .expect("a capture backend");
    }
}

/// A decoded Private-mode frame of the fixture: 24-bit BGR, one frame pixel
/// per screen pixel, and the screen position of its top-left pixel.
struct Picture {
    width: u32,
    origin: [f64; 2],
    bgr: Vec<u8>,
}

impl Picture {
    /// The pixel at a screen position.
    fn at(&self, x: i32, y: i32) -> [u8; 3] {
        let (fx, fy) = (
            (x as f64 - self.origin[0]) as usize,
            (y as f64 - self.origin[1]) as usize,
        );
        let i = (fy * self.width as usize + fx) * 3;
        [self.bgr[i], self.bgr[i + 1], self.bgr[i + 2]]
    }
}

/// The fixture's own window: its handle and `[left, top, right, bottom]`.
fn fixture_window(target: TargetBinding) -> (isize, [i32; 4]) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some((hwnd, w)) = win::probe::windows()
            .into_iter()
            .find(|(_, w)| w.owner == target && w.on_screen)
        {
            let [x, y, width, height] = w.rect.map(|v| v as i32);
            return (hwnd, [x, y, x + width, y + height]);
        }
        assert!(Instant::now() < deadline, "the fixture has no window");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One Private-mode frame of the fixture as the session would send it,
/// decoded with the Windows Imaging Component (which also encoded it).
fn private_picture(capture: &mut dyn Capture, target: TargetBinding) -> Picture {
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat24bppBGR, IWICImagingFactory, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    let bounds = capture.display_bounds(1).unwrap();
    let plan = privacy::plan_capture(&scope, bounds, &capture.windows()).unwrap();
    let f = capture.grab(1, &plan).unwrap();
    assert_eq!(f.owner, Some(target));
    assert_eq!(f.width as f64, plan.region[2], "the fixture's frame is not scaled");
    // SAFETY: COM is initialized by win::init; every buffer outlives its call.
    let bgr = unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
        let stream = factory.CreateStream().unwrap();
        stream.InitializeFromMemory(&f.jpeg).unwrap();
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .unwrap();
        let decoded = decoder.GetFrame(0).unwrap();
        assert_eq!(decoded.GetPixelFormat().unwrap(), GUID_WICPixelFormat24bppBGR);
        let mut bgr = vec![0u8; f.width as usize * f.height as usize * 3];
        decoded.CopyPixels(std::ptr::null(), f.width * 3, &mut bgr).unwrap();
        bgr
    };
    Picture {
        width: f.width,
        origin: [plan.region[0], plan.region[1]],
        bgr,
    }
}

fn fixture_target(fx: &Fixture) -> TargetBinding {
    let deadline = Instant::now() + Duration::from_secs(10);
    let target = loop {
        match win::find_target("freefall-fixture") {
            Ok(t) => break t,
            Err(e) if Instant::now() > deadline => panic!("{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    assert_eq!(target.pid, fx.pid);
    target
}

/// Windows only sends a frame when the window changed, and a capture's
/// buffers keep the size it started with. A window made larger must still be
/// captured whole at once, not cut off at its old size until it next redraws.
#[test]
fn a_window_that_grows_is_captured_whole_without_waiting_for_a_redraw() {
    if !enabled() {
        return;
    }
    use windows::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos};
    win::init().unwrap();
    let fx = fixture();
    let target = fixture_target(&fx);
    let mut capture = win::capture::WinCapture::new(Some(target)).unwrap();
    let (hwnd, [left, top, right, bottom]) = fixture_window(target);
    private_picture(&mut capture, target); // the capture starts at this size

    let (wider, taller) = (right - left + 240, bottom - top + 160);
    // SAFETY: resizes the fixture's own window; no input is sent.
    unsafe {
        SetWindowPos(
            win::probe::hwnd(hwnd),
            None,
            0,
            0,
            wider,
            taller,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .unwrap();
    }
    std::thread::sleep(Duration::from_millis(700)); // repainted, and still again
    let (_, grown) = fixture_window(target);
    assert_eq!(grown, [left, top, left + wider, top + taller]);

    let p = private_picture(&mut capture, target);
    // The window's background: just inside the old bottom-left corner, and
    // just inside the new bottom-right one, which the old size did not reach.
    let old_part = p.at(left + 8, bottom - 8);
    let new_part = p.at(grown[2] - 12, grown[3] - 12);
    let close = old_part.iter().zip(new_part).all(|(a, b)| a.abs_diff(b) <= 24);
    assert!(
        close,
        "the grown part is not the window's: {new_part:?} there, {old_part:?} in the old part"
    );
}

/// More changes than the frame pool has buffers, then stillness: the frame
/// must show the last one. Windows keeps the frames nobody took and drops
/// the new ones, so reading the pool only when a frame is wanted shows an
/// early change and never the final state.
#[test]
fn after_several_changes_the_frame_shows_the_last_one() {
    if !enabled() {
        return;
    }
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, GetWindowRect, SW_HIDE, SW_SHOW, ShowWindow};
    win::init().unwrap();
    let fx = fixture();
    let target = fixture_target(&fx);
    let mut capture = win::capture::WinCapture::new(Some(target)).unwrap();
    let (hwnd, _) = fixture_window(target);
    let mut r = RECT::default();
    // SAFETY: reads the fixture's button (control id 3) and where it is.
    let button = unsafe {
        let button = GetDlgItem(Some(win::probe::hwnd(hwnd)), 3).unwrap();
        GetWindowRect(button, &mut r).unwrap();
        button
    };
    // Dark pixels where the button is: its label, when it is shown.
    let label = |p: &Picture| {
        let mut dark = 0;
        for y in r.top + 4..r.bottom - 4 {
            for x in r.left + 4..r.right - 4 {
                dark += p.at(x, y).iter().all(|c| *c < 110) as u32;
            }
        }
        dark
    };
    let shown = private_picture(&mut capture, target);
    assert!(label(&shown) > 0, "the button's label is in the first frame");

    // Hide, show, hide, show, hide, slowly enough that each is a frame of its
    // own, with no capture in between. Nothing is sent to the fixture's input.
    for i in 0..5 {
        // SAFETY: shows or hides the fixture's own button.
        let _ = unsafe { ShowWindow(button, if i % 2 == 0 { SW_HIDE } else { SW_SHOW }) };
        std::thread::sleep(Duration::from_millis(400));
    }
    let hidden = private_picture(&mut capture, target);
    assert_eq!(
        label(&hidden),
        0,
        "the frame shows an earlier change: the button is hidden now"
    );
}

#[test]
fn the_hooks_see_the_users_escape_twice_and_ignore_the_agents() {
    if !enabled() {
        return;
    }
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_ESCAPE,
    };
    let monitor = win::monitor::Monitor::start().unwrap();
    let esc = |extra: usize| {
        let key = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: extra,
                },
            },
        };
        let inputs = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
        // SAFETY: two initialized keyboard records.
        unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        std::thread::sleep(Duration::from_millis(50));
    };
    // The agent's own Esc (tagged) twice: ignored.
    esc(freefall_windows::keys::EXTRA_INFO);
    esc(freefall_windows::keys::EXTRA_INFO);
    std::thread::sleep(Duration::from_millis(200));
    let mut a = InputArbiter::new();
    let decisions: Vec<Decision> = monitor.drain().into_iter().map(|e| a.observe(e, true)).collect();
    assert!(!decisions.is_empty(), "the hooks saw nothing");
    assert!(decisions.iter().all(|d| *d == Decision::Ignore), "{decisions:?}");
    // The same keys untagged (as if the user pressed them): Esc twice stops everything.
    esc(0);
    esc(0);
    std::thread::sleep(Duration::from_millis(200));
    let decisions: Vec<Decision> = monitor.drain().into_iter().map(|e| a.observe(e, true)).collect();
    assert!(decisions.contains(&Decision::KillAll), "{decisions:?}");
}

/// Drive mode is not reachable from the binary yet (runner.rs refuses it);
/// this drives the real input backend directly on the runner's desktop.
#[test]
fn drive_holds_are_tracked_released_and_kept_on_the_target() {
    if !enabled() {
        return;
    }
    use freefall_client_core::plan::PlannedEvent;
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    win::init().unwrap();
    let fx = fixture();
    let deadline = Instant::now() + Duration::from_secs(10);
    let target = loop {
        match win::find_target("freefall-fixture") {
            Ok(t) => break t,
            Err(e) if Instant::now() > deadline => panic!("{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    assert_eq!(target.pid, fx.pid);
    let mut b = win::backends(Some(target), false).unwrap();
    // SAFETY: reads key state only.
    let lshift_down = || unsafe { GetAsyncKeyState(0xA0) } < 0;

    // Full screen drive: hold shift, then a second post is not blocked by
    // the agent's own shift (the modifier guard leaves it out).
    let hold = [PlannedEvent::KeyDown { key: "shift".into() }];
    assert_eq!(b.input.post(&hold, Mode::Drive, None).unwrap(), "hid-events");
    assert!(lshift_down());
    assert_eq!(b.input.held(), ["shift"]);
    assert!(
        b.input
            .post(&[PlannedEvent::Sleep { ms: 1 }], Mode::Drive, None)
            .is_ok(),
        "own hold is not the user's"
    );
    // Esc twice, takeover and exit all go through release_all.
    assert_eq!(b.input.release_all().unwrap(), ["shift"]);
    assert!(!lshift_down(), "shift is up again");
    assert!(b.input.held().is_empty());

    // Private mode drive: a point far outside the fixture's window is refused
    // before anything is sent (the fixture sits at 120,120, 440x200).
    let away = [
        PlannedEvent::MouseMove { x: 5.0, y: 5.0 },
        PlannedEvent::MouseDown {
            button: freefall_client_core::lines::Button::Left,
        },
    ];
    assert!(
        b.input
            .post(&away, Mode::Drive, Some(target))
            .unwrap_err()
            .contains("off_target_window")
    );
    assert!(b.input.held().is_empty(), "nothing went down");
}

#[test]
fn background_typing_delivers_to_unfocused_child_controls_and_catches_drops() {
    if !enabled() {
        return;
    }
    use freefall_client_core::plan::PlannedEvent;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, ES_MULTILINE, ES_PASSWORD,
        ES_READONLY, GetForegroundWindow, GetMessageW, GetWindowTextW, MSG, PostMessageW, PostQuitMessage,
        RegisterClassW, SW_SHOWNOACTIVATE, SendMessageW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
        WM_CLOSE, WM_DESTROY, WNDCLASSW, WS_BORDER, WS_CHILD, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::{PCWSTR, w};

    const WM_SETTEXT: u32 = 0x000C;
    const EM_LIMITTEXT: u32 = 0x00C5;
    /// The test window drops its thread's keyboard focus (`clear_focus`).
    const WM_CLEAR_FOCUS: u32 = 0x8001; // WM_APP + 1
    /// How many WM_CLEAR_FOCUS the test window has handled.
    static FOCUS_CLEARED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_CLEAR_FOCUS => {
                // SAFETY: drops this test UI thread's own keyboard focus.
                unsafe {
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(None);
                }
                FOCUS_CLEARED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                LRESULT(0)
            }
            WM_CLOSE => {
                // SAFETY: closes our own test window.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                // SAFETY: stops our test UI thread's message loop.
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            // SAFETY: default handling for all other messages.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn text_of(h: HWND) -> String {
        let mut buf = [0u16; 512];
        // SAFETY: plain window text read on our test control.
        let n = unsafe { GetWindowTextW(h, &mut buf) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    let (prev_pointer, prev_fg) = desktop_position();
    let (tx, rx) = channel();
    let ui = std::thread::spawn(move || {
        // SAFETY: self-contained Win32 test window shown without stealing foreground focus.
        unsafe {
            let _ = LoadLibraryW(w!("Msftedit.dll"));
            let inst = GetModuleHandleW(None).unwrap();
            let class = w!("FreefallBgTypeTest");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst.into(),
                lpszClassName: class,
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let main = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("Freefall Background Type Test"),
                // Not WS_VISIBLE: CreateWindowExW would show it activated, and
                // the frame would hold the thread's focus and take the keys.
                WS_POPUP | WS_BORDER,
                160,
                160,
                420,
                240,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .unwrap();
            let child = |cls: PCWSTR, init: PCWSTR, style: u32, y: i32| {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    cls,
                    init,
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                    12,
                    y,
                    380,
                    28,
                    Some(main),
                    None,
                    Some(inst.into()),
                    None,
                )
                .unwrap()
            };
            let rich_rw = child(w!("RICHEDIT50W"), w!(""), WS_BORDER.0 | ES_MULTILINE as u32, 12);
            let edit_pw = child(
                w!("EDIT"),
                w!("secret-val"),
                WS_BORDER.0 | (ES_PASSWORD | ES_READONLY | ES_AUTOHSCROLL) as u32,
                52,
            );
            let edit_ro = child(
                w!("EDIT"),
                w!("fixed"),
                WS_BORDER.0 | (ES_READONLY | ES_AUTOHSCROLL) as u32,
                92,
            );
            let edit_extra = child(w!("EDIT"), w!(""), WS_BORDER.0 | ES_AUTOHSCROLL as u32, 132);
            let _ = ShowWindow(edit_extra, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
            let _ = ShowWindow(main, SW_SHOWNOACTIVATE);
            tx.send([
                main.0 as isize,
                rich_rw.0 as isize,
                edit_pw.0 as isize,
                edit_ro.0 as isize,
                edit_extra.0 as isize,
            ])
            .unwrap();
            let mut msg = MSG::default();
            while freefall_windows::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0)
                == freefall_windows::hooks::Pumped::Message
            {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });

    let handles = rx.recv_timeout(Duration::from_secs(5)).expect("bg ui window");
    let [main, rich_rw, edit_pw, edit_ro, edit_extra] = handles.map(|h| HWND(h as *mut _));

    struct Cleanup(HWND, Option<std::thread::JoinHandle<()>>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            // SAFETY: closes our own test window.
            unsafe {
                let _ = PostMessageW(Some(self.0), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            if let Some(h) = self.1.take() {
                let _ = h.join();
            }
        }
    }
    let _cleanup = Cleanup(main, Some(ui));
    // Distinguish a genuine focus theft from an unrelated runner foreground
    // change, with a stage-specific assertion and the actual target HWND.
    let assert_desktop = |stage: &str| {
        use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
        let actual = desktop_position();
        let mut foreground_pid = 0;
        if actual.1 != 0 {
            // SAFETY: query the ownership of the reported foreground window.
            unsafe {
                GetWindowThreadProcessId(HWND(actual.1 as *mut _), Some(&mut foreground_pid));
            }
        }
        eprintln!(
            "background E2E {stage}: desktop {actual:?}, foreground pid {foreground_pid}, fixture HWND {:?} pid {}",
            main.0,
            std::process::id()
        );
        assert_eq!(
            actual,
            (prev_pointer, prev_fg),
            "background E2E {stage}: changed cursor or foreground"
        );
        assert_ne!(
            actual.1, main.0 as isize,
            "fixture must remain nonforeground during {stage}"
        );
    };
    assert_desktop("fixture shown without activation");

    win::init().unwrap();
    let me = std::process::id();
    let target = TargetBinding {
        pid: me,
        start_time: win::probe::start_time(me).unwrap(),
    };
    let mut b = win::backends(Some(target), true).unwrap();

    let thread_focus = || {
        use windows::Win32::UI::WindowsAndMessaging::{GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId};
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: plain queries on our own test window's thread.
        unsafe {
            let thread = GetWindowThreadProcessId(main, None);
            let _ = GetGUIThreadInfo(thread, &mut gui);
        }
        gui.hwndFocus.0 as isize | gui.hwndCaret.0 as isize
    };
    // The synthetic app explicitly clears its own thread focus so the
    // nonforeground routing path must choose a unique or virtually selected
    // control. Clearing focus must itself leave desktop foreground alone.
    // Waiting for the window also flushes previously posted messages.
    let clear_focus = || {
        let seen = FOCUS_CLEARED.load(std::sync::atomic::Ordering::SeqCst);
        // SAFETY: posts to our own test window.
        unsafe {
            let _ = PostMessageW(Some(main), WM_CLEAR_FOCUS, WPARAM(0), LPARAM(0));
        }
        let start = std::time::Instant::now();
        while FOCUS_CLEARED.load(std::sync::atomic::Ordering::SeqCst) == seen || thread_focus() != 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "the test window kept its focus"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    // `main` is shown without being activated, and its thread holds no
    // keyboard focus: the reported bug's state (an app in the background,
    // Windows reports no focus). Typing finds the single visible writable
    // RichEdit child (skipping hidden, password and read-only fields),
    // delivers "Hello" without stealing foreground focus, and verifies arrival.
    clear_focus();
    assert_desktop("fixture focus cleared");
    b.input
        .post(
            &[PlannedEvent::Unicode { text: "Hello".into() }],
            Mode::Background,
            Some(target),
        )
        .unwrap();
    assert_eq!(text_of(rich_rw), "Hello");
    assert_desktop("unique RichEdit typed without focus");

    // Showing a second writable field without clicking makes the target ambiguous.
    unsafe {
        let _ = ShowWindow(edit_extra, windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE);
    }
    assert_desktop("second field shown");
    let err = b
        .input
        .post(
            &[PlannedEvent::Unicode { text: "ambig".into() }],
            Mode::Background,
            Some(target),
        )
        .unwrap_err();
    assert!(err.starts_with("type_not_delivered: "), "{err}");
    assert_desktop("ambiguous target rejected");

    use freefall_client_core::lines::Button;
    let center = |h: HWND| {
        let mut r = windows::Win32::Foundation::RECT::default();
        // SAFETY: plain rect read on our test control.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(h, &mut r);
        }
        ((r.left + r.right) as f64 / 2.0, (r.top + r.bottom) as f64 / 2.0)
    };
    let click = |h: HWND| {
        let (x, y) = center(h);
        [
            PlannedEvent::MouseMove { x, y },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
        ]
    };
    // What the key target sees, for a failure message.
    let state = |h: HWND| {
        use windows::Win32::UI::WindowsAndMessaging::{GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId};
        let (x, y) = center(h);
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: plain queries on our own test windows.
        let at = unsafe {
            let _ = GetGUIThreadInfo(GetWindowThreadProcessId(main, None), &mut gui);
            windows::Win32::UI::WindowsAndMessaging::WindowFromPoint(windows::Win32::Foundation::POINT {
                x: x as i32,
                y: y as i32,
            })
        };
        format!(
            "field {:?} main {:?} rich {:?}; at its center {:?}; focus {:?} caret {:?} active {:?}; fg {:?}",
            h.0,
            main.0,
            rich_rw.0,
            at.0,
            gui.hwndFocus.0,
            gui.hwndCaret.0,
            gui.hwndActive.0,
            unsafe { GetForegroundWindow() }.0,
        )
    };

    // Native Windows Edit controls activate their thread when they handle a
    // raw button-down. In a nonforeground app Freefall must select the
    // intended text target virtually, without sending a mouse message.
    let before_click = state(edit_extra);
    assert_eq!(
        b.input
            .post(&click(edit_extra), Mode::Background, Some(target))
            .unwrap(),
        "virtual-text-target"
    );
    assert_desktop("virtual nonforeground writable Edit click");
    assert_eq!(thread_focus(), 0, "virtual click may not establish real keyboard focus");
    clear_focus();
    assert_desktop("fixture focus remains cleared after virtual click");
    let after_click = state(edit_extra);
    b.input
        .post(
            &[PlannedEvent::Unicode { text: "xy".into() }],
            Mode::Background,
            Some(target),
        )
        .unwrap();
    let typed = text_of(edit_extra);
    if typed != "xy" {
        // Does a classic Edit take WM_CHAR without focus at all?
        // SAFETY: posts to our own test control.
        unsafe {
            let _ = PostMessageW(Some(edit_extra), 0x0102, WPARAM('q' as usize), LPARAM(1));
        }
        std::thread::sleep(Duration::from_millis(300));
        panic!(
            "edit_extra {:?} rich {:?}; before click: {before_click}; after click: {after_click}; \
             a direct WM_CHAR q gives {:?}",
            typed,
            text_of(rich_rw),
            text_of(edit_extra),
        );
    }
    assert_eq!(text_of(rich_rw), "Hello");
    assert_eq!(text_of(edit_ro), "fixed");
    assert_desktop("typed into exact virtually selected writable Edit");

    // A drag on the nonforeground password Edit cannot safely be simulated
    // as raw mouse events: it would potentially activate the native control.
    // Refuse the complete drag before posting a button-down and retain the
    // last virtual target (public #1155 routing regression).
    let (px, py) = center(edit_pw);
    let err = b
        .input
        .post(
            &[
                PlannedEvent::MouseMove { x: px, y: py },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseMove { x: px + 4.0, y: py },
                PlannedEvent::MouseUp { button: Button::Left },
            ],
            Mode::Background,
            Some(target),
        )
        .unwrap_err();
    assert!(err.starts_with("background_focus"), "{err}");
    assert_desktop("nonforeground password drag rejected");
    clear_focus();
    b.input
        .post(
            &[PlannedEvent::Unicode { text: "z".into() }],
            Mode::Background,
            Some(target),
        )
        .unwrap();
    assert_eq!(text_of(edit_extra), "xyz");
    assert_desktop("previous selection survived refused drag");

    // A virtual click names the password field, but typing must be refused;
    // it must neither activate the window nor type into another field.
    assert_eq!(
        b.input.post(&click(edit_pw), Mode::Background, Some(target)).unwrap(),
        "virtual-text-target"
    );
    assert_desktop("virtual password selection");
    clear_focus();
    let err = b
        .input
        .post(
            &[PlannedEvent::Unicode {
                text: "pw-secret".into(),
            }],
            Mode::Background,
            Some(target),
        )
        .unwrap_err();
    assert_eq!(err, freefall_windows::winlist::MAY_BE_PASSWORD);
    assert!(!err.contains("pw-secret"), "error must not leak typed text: {err}");
    assert_eq!(text_of(edit_extra), "xyz");
    assert_eq!(text_of(rich_rw), "Hello");
    assert_desktop("secure text refused");

    // A virtually selected read-only field must not fall through to a
    // writable field either. The OS would normally discard such typing.
    assert_eq!(
        b.input.post(&click(edit_ro), Mode::Background, Some(target)).unwrap(),
        "virtual-text-target"
    );
    assert_desktop("virtual read-only selection");
    let err = b
        .input
        .post(
            &[PlannedEvent::Unicode {
                text: "readonly-ignored".into(),
            }],
            Mode::Background,
            Some(target),
        )
        .unwrap_err();
    assert_eq!(err, "bad_command: the field is read-only");
    assert_eq!(text_of(edit_ro), "fixed");
    assert_eq!(text_of(rich_rw), "Hello");
    assert_eq!(text_of(edit_extra), "xyz");
    assert_desktop("read-only text refused without fallback");

    // Part of the text kept (EM_LIMITTEXT=3) is delivered, not a drop: a
    // "not delivered" would invite typing it all again (public #1155 review).
    assert_eq!(
        b.input
            .post(&click(edit_extra), Mode::Background, Some(target))
            .unwrap(),
        "virtual-text-target"
    );
    clear_focus();
    assert_desktop("reselected writable field without native focus");
    let empty_u16 = [0u16];
    unsafe {
        SendMessageW(
            edit_extra,
            WM_SETTEXT,
            Some(WPARAM(0)),
            Some(LPARAM(empty_u16.as_ptr() as isize)),
        );
        SendMessageW(edit_extra, EM_LIMITTEXT, Some(WPARAM(3)), Some(LPARAM(0)));
    }
    b.input
        .post(
            &[PlannedEvent::Unicode { text: "123456".into() }],
            Mode::Background,
            Some(target),
        )
        .unwrap();
    assert_eq!(text_of(edit_extra), "123");
    assert_desktop("truncated accepted text");
    // A field whose text does not change at all fails, without the text.
    let err = b
        .input
        .post(
            &[PlannedEvent::Unicode { text: "456".into() }],
            Mode::Background,
            Some(target),
        )
        .unwrap_err();
    assert!(err.starts_with("type_not_delivered: "), "{err}");
    assert!(!err.contains("456"), "error must not leak typed text: {err}");
    assert_desktop("undelivered text rejected");
}

/// An actual Private-mode fixture with actual capture, UI Automation and input.
/// The peer is a deterministic in-memory transport so even a malformed or
/// deliberately unsafe brain command can be tested without a provider key.
fn controlled_fixture(
    mode: Mode,
) -> (
    Fixture,
    Client<freefall_client_core::transport::MemTransport>,
    freefall_client_core::transport::MemTransport,
    u32,
) {
    use freefall_client_core::transport::{Transport, mem_pair};
    win::init().unwrap();
    let fx = fixture();
    let target = fixture_target(&fx);
    let mut backends = win::backends(Some(target), true).unwrap();
    let frames = Rc::new(RefCell::new(Vec::new()));
    let trees = Rc::new(RefCell::new(Vec::new()));
    backends.capture = Box::new(RecordingCapture {
        inner: backends.capture,
        frames: frames.clone(),
    });
    backends.ax = Box::new(RecordingAx {
        inner: backends.ax,
        trees: trees.clone(),
        reads: Rc::new(RefCell::new(Vec::new())),
    });
    let mut cfg = ClientConfig::new(CLIENT_NAME);
    cfg.mode = mode;
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    let (client, mut peer) = mem_pair();
    peer.send_text(r#"{"type":"session.created","data":{"session":"s1","brain":"fixture-wire"}}"#.into())
        .unwrap();
    let mut c = Client::new(cfg, client, backends);
    c.start(Duration::from_secs(5)).unwrap();
    assert!(c.capture_once().unwrap());
    let (owner, w, h) = *frames.borrow().last().unwrap();
    assert_eq!(owner, Some(target));
    let (table, _) = privacy::element_table(trees.borrow().last().unwrap(), target, [w, h]);
    let button = table
        .iter()
        .find(|e| e.title.as_deref() == Some("Press me"))
        .and_then(|e| e.n)
        .expect("fixture's actual UIA button");
    (fx, c, peer, button)
}

fn fixture_press(id: &str, mode: Mode, button: u32) -> freefall_client_core::protocol::WireCommand {
    use freefall_client_core::protocol::{ElementRef, WireCommand};
    WireCommand {
        cmd_id: id.into(),
        line: format!("press #{button}"),
        seq: None,
        frame_seq: Some(1),
        mode: Some(mode),
        target: None,
        // First captured element table, built from the real fixture above.
        element: Some(ElementRef {
            table: "t1".into(),
            n: button,
        }),
        confirmed: Some(true),
    }
}

/// Defense in depth: even a peer that sends a valid reference to a real
/// enabled button and claims user confirmation cannot press it in Guide.
#[test]
fn guide_session_refuses_an_acting_command_on_the_real_fixture() {
    if !enabled() {
        return;
    }
    use freefall_client_core::protocol::{Commands, Say, encode, ev};
    use freefall_client_core::transport::Transport;
    let (fx, mut c, mut peer, button) = controlled_fixture(Mode::Guide);
    let before = desktop_position();
    peer.send_text(encode(
        ev::SAY,
        Some("s1"),
        0.0,
        1,
        &Say {
            text: "The button is labelled Press me.".into(),
        },
    ))
    .unwrap();
    c.pump(Duration::from_secs(1)).unwrap();
    assert_eq!(c.said, ["The button is labelled Press me."]);

    peer.send_text(encode(
        ev::COMMANDS,
        Some("s1"),
        0.0,
        2,
        &Commands {
            cmds: vec![fixture_press("guide-press", Mode::Guide, button)],
            frame_seq: Some(1),
        },
    ))
    .unwrap();
    c.pump(Duration::from_secs(1)).unwrap();
    let refused = c.results.iter().find(|r| r.cmd_id == "guide-press").unwrap();
    assert!(!refused.ok);
    assert_eq!(refused.error.as_deref(), Some("bad_command: guide mode never acts"));
    // Real fixture would print a press even if the client incorrectly reported a refusal.
    assert!(matches!(
        fx.out.recv_timeout(Duration::from_millis(300)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    assert_eq!(desktop_position(), before);
}

/// Guide coordinates represent a captured region, not permission to point
/// at stale desktop pixels. Moving the real fixture invalidates the old
/// frame. Only a freshly captured frame may map a new guide point.
#[test]
fn moving_the_real_private_window_invalidates_old_guide_coordinates() {
    if !enabled() {
        return;
    }
    use freefall_client_core::protocol::WireCommand;
    use windows::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos};
    let (fx, mut c, _peer, _) = controlled_fixture(Mode::Guide);
    let target = fixture_target(&fx);
    let (hwnd, [left, top, _, _]) = fixture_window(target);
    let mut point = WireCommand {
        cmd_id: "guide-point".into(),
        line: "point 20 20".into(),
        seq: None,
        frame_seq: Some(1),
        mode: Some(Mode::Guide),
        target: None,
        element: None,
        confirmed: None,
    };
    let before = desktop_position();
    let (x, y) = c.guide_point(&point).expect("fresh frame maps to the current fixture");
    // SAFETY: moves only the synthetic fixture, without activating it.
    unsafe {
        SetWindowPos(
            win::probe::hwnd(hwnd),
            None,
            left + 40,
            top + 40,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let (new_left, new_top) = loop {
        let (_, [new_left, new_top, _, _]) = fixture_window(target);
        if (left, top) != (new_left, new_top) {
            break (new_left, new_top);
        }
        assert!(Instant::now() < deadline, "fixture did not move");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        c.guide_point(&point),
        None,
        "old frame must not place a marker at stale coordinates"
    );
    assert!(c.capture_once().unwrap(), "fresh capture after moving");
    point.frame_seq = Some(2);
    let (nx, ny) = c.guide_point(&point).expect("new frame maps safely");
    assert!((nx - x - f64::from(new_left - left)).abs() <= 1.0);
    assert!((ny - y - f64::from(new_top - top)).abs() <= 1.0);
    assert_eq!(desktop_position(), before);
}

/// An Esc pair seen by the real Win32 hooks cancels the entire queued batch,
/// including a real UI Automation press waiting behind an unfinished delay.
/// A deliberately late command from the peer cannot resume the stopped session.
#[test]
fn escape_stops_real_session_queue_and_refuses_late_commands() {
    if !enabled() {
        return;
    }
    use freefall_client_core::protocol::{Commands, WireCommand, encode, ev};
    use freefall_client_core::transport::Transport;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_ESCAPE,
    };
    let (fx, mut c, mut peer, button) = controlled_fixture(Mode::Background);
    let monitor = win::monitor::Monitor::start().unwrap();
    c.set_user_monitor(Box::new(move || monitor.drain()));
    let before = desktop_position();
    let batch = Commands {
        cmds: vec![
            WireCommand {
                cmd_id: "before-stop".into(),
                line: "wait 10000".into(),
                seq: None,
                frame_seq: None,
                mode: Some(Mode::Background),
                target: None,
                element: None,
                confirmed: None,
            },
            fixture_press("queued-press", Mode::Background, button),
        ],
        frame_seq: Some(1),
    };
    peer.send_text(encode(ev::COMMANDS, Some("s1"), 0.0, 1, &batch))
        .unwrap();
    c.pump(Duration::from_secs(1)).unwrap();
    assert!(!c.stopped() && c.results.is_empty(), "the wait must still be pending");

    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_ESCAPE,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0, // untagged, not the agent's own input
            },
        },
    };
    let pair = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
    // SAFETY: only initialized Esc records; this opt-in test owns its desktop.
    unsafe {
        assert_eq!(SendInput(&pair, size_of::<INPUT>() as i32), 2);
    }
    std::thread::sleep(Duration::from_millis(50));
    let stop_sent = Instant::now();
    unsafe {
        assert_eq!(SendInput(&pair, size_of::<INPUT>() as i32), 2);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while !c.stopped() {
        c.poll_user().unwrap();
        assert!(Instant::now() < deadline, "the session did not stop after Esc twice");
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!(
        "native E2E: second Esc to session stop (ms): {}",
        stop_sent.elapsed().as_millis()
    );
    for id in ["before-stop", "queued-press"] {
        let r = c.results.iter().find(|r| r.cmd_id == id).unwrap();
        assert!(!r.ok);
        assert!(r.error.as_deref().is_some_and(|e| e.contains("interrupted")));
    }
    let late = Commands {
        cmds: vec![fixture_press("late-press", Mode::Background, button)],
        frame_seq: Some(1),
    };
    peer.send_text(encode(ev::COMMANDS, Some("s1"), 0.0, 2, &late)).unwrap();
    c.pump(Duration::from_secs(1)).unwrap();
    let refused = c.results.iter().find(|r| r.cmd_id == "late-press").unwrap();
    assert!(!refused.ok);
    assert!(refused.error.as_deref().is_some_and(|e| e.contains("stopped")));
    assert!(!c.capture_once().unwrap(), "a stopped session must not capture again");
    assert!(matches!(
        fx.out.recv_timeout(Duration::from_millis(300)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    assert_eq!(desktop_position(), before);
}

/// Created by the production GUI's native window code, not a test substitute.
#[test]
fn native_hud_shows_without_activation_and_passive_surface_is_click_through() {
    if !enabled() {
        return;
    }
    use windows::Win32::Foundation::{LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow};
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowRect, GetWindowTextW, HTTRANSPARENT,
        IsWindowVisible, MA_NOACTIVATE, SendMessageW, WDA_EXCLUDEFROMCAPTURE, WM_MOUSEACTIVATE, WM_NCHITTEST,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT,
    };
    win::init().unwrap();
    let fx = fixture();
    let (_, [left, top, right, bottom]) = fixture_window(fixture_target(&fx));
    let (x, y) = ((left + right) / 2, (top + bottom) / 2);
    let before = desktop_position();
    let hud = win::hud::HudWindows::new().expect("create the native GUI overlay");
    hud.show().expect("show native GUI without taking focus");
    hud.point(x as f64, y as f64)
        .expect("show guide ring at a real screen point");
    let answer = "Guide only — 请点击这里。\nNo computer input.";
    hud.say(answer).expect("show the native multi-line caption");
    let status = hud.status_hwnd();
    let controls = hud.button_hwnd();
    let point = hud.point_hwnd();
    let caption = hud.caption_hwnd();
    // SAFETY: query/paint these production HUD windows, which live on
    // this thread; the hit-test message is a query, not a click.
    unsafe {
        for h in [status, controls, point, caption] {
            assert!(IsWindowVisible(h).as_bool(), "the HUD window was not shown");
            // Execute the real GDI paint synchronously, not just class registration.
            assert!(RedrawWindow(Some(h), None, None, RDW_INVALIDATE | RDW_UPDATENOW).as_bool());
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            assert_ne!(ex & WS_EX_NOACTIVATE.0, 0, "HUD windows cannot activate implicitly");
            let mut affinity = 0;
            GetWindowDisplayAffinity(h, &mut affinity).unwrap();
            assert_eq!(
                affinity, WDA_EXCLUDEFROMCAPTURE.0,
                "the production HUD itself must be marked excluded from capture on supported Windows"
            );
        }
        let control_ex = GetWindowLongPtrW(controls, GWL_EXSTYLE) as u32;
        assert_eq!(control_ex & WS_EX_TRANSPARENT.0, 0, "Stop must receive clicks");
        let activation = SendMessageW(controls, WM_MOUSEACTIVATE, Some(WPARAM(0)), Some(LPARAM(0)));
        assert_eq!(activation.0, MA_NOACTIVATE as isize, "Stop must not take focus");
        let mut text = [0u16; 512];
        let length = GetWindowTextW(caption, &mut text).max(0) as usize;
        assert_eq!(String::from_utf16_lossy(&text[..length]), answer);
        for h in [status, point, caption] {
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            assert_ne!(ex & WS_EX_LAYERED.0, 0);
            assert_ne!(ex & WS_EX_TRANSPARENT.0, 0, "passive surface must be click-through");
            let mut r = RECT::default();
            GetWindowRect(h, &mut r).unwrap();
            assert!(r.right > r.left && r.bottom > r.top);
            let (cx, cy) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
            if h == point {
                assert!((cx - x).abs() <= 1 && (cy - y).abs() <= 1, "guide ring at wrong point");
            }
            // LPARAM of WM_NCHITTEST is screen x/y signed 16-bit coordinates.
            let pt = ((cy & 0xffff) << 16) | (cx & 0xffff);
            let hit = SendMessageW(h, WM_NCHITTEST, Some(WPARAM(0)), Some(LPARAM(pt as isize)));
            assert_eq!(hit.0, HTTRANSPARENT as isize, "passive HUD hit-test");
        }
    }
    assert_eq!(
        desktop_position(),
        before,
        "showing the native HUD stole focus or mouse"
    );
    assert!(hud.point(f64::NAN, 0.0).is_err(), "invalid point must be rejected");
    assert!(
        !unsafe { IsWindowVisible(point) }.as_bool(),
        "invalid point must hide stale ring"
    );
    hud.say("").unwrap();
    assert!(
        !unsafe { IsWindowVisible(caption) }.as_bool(),
        "cleared answer must hide caption"
    );
    hud.hide();
    assert_eq!(desktop_position(), before, "hiding the native HUD stole focus or mouse");
}

/// Exercises the production GUI process entry point, without a model, screen
/// share approval or microphone. A demo is clearly labelled and nonactivating.
#[test]
fn gui_executable_demo_opens_and_closes_native_windows_without_stealing_focus() {
    if !enabled() {
        return;
    }
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowTextW, GetWindowThreadProcessId, IsWindow, IsWindowVisible, PostMessageW, WM_CLOSE,
    };
    use windows::core::{PCWSTR, w};
    win::init().unwrap();
    let fx = fixture();
    let _ = fixture_window(fixture_target(&fx));
    let before = desktop_position();
    let mut gui = Proc(
        Command::new(env!("CARGO_BIN_EXE_freefall-gui"))
            .arg("--demo")
            .args(["--lang", "en-US"])
            .spawn()
            .expect("start the real GUI executable"),
    );
    let pid = gui.0.id();
    let own_window = |class: PCWSTR| -> Option<HWND> {
        // SAFETY: looking up our test process' own top-level window by its
        // production class. Reject another process rather than closing it.
        unsafe {
            let h = FindWindowW(class, None).ok()?;
            let mut owner = 0;
            GetWindowThreadProcessId(h, Some(&mut owner));
            (owner == pid).then_some(h)
        }
    };
    let window_title = |status: HWND| {
        let mut value = [0u16; 512];
        // SAFETY: top-level window text, no foreign edit or password reads.
        let len = unsafe { GetWindowTextW(status, &mut value) }.max(0) as usize;
        String::from_utf16_lossy(&value[..len])
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let (status, control, point, caption, launcher) = loop {
        if let (Some(status), Some(control), Some(point), Some(caption), Some(launcher)) = (
            own_window(w!("FreefallHudStatus")),
            own_window(w!("FreefallHudControl")),
            own_window(w!("FreefallGuidePoint")),
            own_window(w!("FreefallHudCaption")),
            own_window(w!("FreefallLauncher")),
        ) {
            // SAFETY: read visibility of the GUI process' windows.
            if unsafe {
                [status, control, point, caption]
                    .into_iter()
                    .all(|h| IsWindowVisible(h).as_bool())
                    && !IsWindowVisible(launcher).as_bool()
            } && window_title(status).contains("Demo")
                && window_title(caption).contains("local demo")
            {
                break (status, control, point, caption, launcher);
            }
        }
        assert!(
            gui.0.try_wait().unwrap().is_none(),
            "GUI exited before its native preview became visible"
        );
        assert!(Instant::now() < deadline, "GUI preview did not become visible");
        std::thread::sleep(Duration::from_millis(30));
    };
    let title = window_title(status);
    assert!(
        title.contains("Demo") && title.contains("no screen or audio"),
        "{title:?}"
    );
    assert_eq!(desktop_position(), before, "production GUI demo stole focus or pointer");
    // SAFETY: closes only the GUI process launched by this test.
    unsafe {
        PostMessageW(Some(launcher), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(code) = gui.0.try_wait().unwrap() {
            assert!(code.success(), "GUI close failed: {code}");
            break;
        }
        assert!(Instant::now() < deadline, "GUI did not exit on close");
        std::thread::sleep(Duration::from_millis(30));
    }
    for h in [status, control, point, caption] {
        assert!(
            !unsafe { IsWindow(Some(h)) }.as_bool(),
            "GUI left an overlay window open"
        );
    }
    assert_eq!(desktop_position(), before);
}
