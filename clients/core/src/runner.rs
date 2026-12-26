//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows [--fake] [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|guide] [--private NAME] [--seconds N]
//!                  [--yes] [--show-password-managers]
//! ```
//!
//! Password manager windows are blacked out of every frame unless
//! `--show-password-managers` is given.
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A headless client denies every confirmation.

use std::time::{Duration, Instant};

use crate::backend::Backends;
use crate::consent;
use crate::disclosure;
use crate::fakes;
use crate::owner;
use crate::privacy::{CaptureScope, TargetBinding, WindowInfo, private_display};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, DisplayInfo, Mode};
use crate::session::{ANOTHER_FREEFALL, Client, ClientConfig, UserMonitor};
use crate::transport::{Transport, WsTransport};

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    /// Accept the recipients the run names without being asked (real runs
    /// ask in the terminal before the first frame).
    pub yes: bool,
    /// Send password manager windows as they are (`--show-password-managers`);
    /// by default every frame blacks them out.
    pub show_password_managers: bool,
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        brain: DEFAULT_BRAIN_URL.into(),
        text: None,
        mode: Mode::DryRun,
        private: None,
        fake: false,
        seconds: 30,
        yes: false,
        show_password_managers: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background, guide or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--yes" => a.yes = true,
            "--show-password-managers" => a.show_password_managers = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    // TODO(drive): drive stays refused until (1) a consent flow exists and
    // (2) the drive fixes from the #55 review have run on a real Windows
    // desktop: held keys left out of the modifier guard and released on Esc
    // twice, takeover, a cut-short SendInput and exit (plan::Held,
    // Input::release_all, Client's Drop); takeover firing while a batch runs
    // (Client::poll_user before every command); drive points and keys
    // refused outside the target in Private mode (keys::require_on_target).
    // All are built and tested with fakes; none has run on Windows yet.
    if a.mode == Mode::Drive {
        return Err("drive mode needs the app's consent flow, which this headless client does not have".into());
    }
    // Background acts only on a bound app, and only --private binds one: a full
    // screen session would answer every acting line with no_target_app (#1155).
    if a.mode == Mode::Background && a.private.is_none() {
        return Err("background mode acts on one app: add --private APP, for example --private notepad".into());
    }
    if a.text.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err("--text needs a non-empty request".into());
    }
    Ok(a)
}

/// Platforms whose `--private` session starts on the display showing the
/// bound app (`private_display`) instead of display 1. On Windows and X11
/// the app can sit on any monitor; a Wayland window stream is one display,
/// which this picks too. macOS keeps display 1.
fn picks_private_display(platform: Option<&str>) -> bool {
    matches!(platform, Some("windows" | "linux"))
}

/// The display a `--private` session starts on when there are several: the
/// one showing most of the bound app's top window. On Linux a window may not
/// count as on screen yet at startup (X11 marks a window it starts tracking
/// as not painted until Damage reports it drawn), so with none found the
/// session starts on display 1, as before; capture still checks the bound
/// instance on every frame. Windows keeps refusing (None).
fn startup_private_display(
    platform: Option<&str>,
    binding: TargetBinding,
    displays: &[DisplayInfo],
    windows: &[WindowInfo],
) -> Option<u32> {
    private_display(binding, displays, windows).or_else(|| (platform == Some("linux")).then_some(1))
}

pub const USAGE: &str = "usage: [--fake] [--brain URL] [--text TEXT] [--mode dry-run|background|guide] [--private NAME] [--seconds N] [--yes] [--show-password-managers]
Without --text, check the brain connection and exit. The default mode is dry-run.
--fake uses a simulated desktop. It does not select an offline model.";

/// Handle help and argument errors before opening any desktop backend.
pub fn cli_args() -> Result<Args, i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    parse_args(&args).map_err(|message| {
        if message == USAGE {
            println!("{message}");
            0
        } else {
            eprintln!("{message}");
            2
        }
    })
}

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const TASK_TIMEOUT: &str = "timed out before the task ended";
/// Brain errors that refuse the request itself: the model has no key, a
/// scripted demo model was asked to act outside dry-run, or the model spec
/// can never work (a vendor with no model, public #2487).
const REFUSED_REQUEST: [&str; 3] = ["missing_key", "dry_run_only", "bad_config"];
/// What a run without `--text` prints: it captured nothing.
pub const NO_SCREEN_SENT: &str = "connected, no screen sent (no --text: connection check only)";
/// Printed for a brain this launch did not start: it holds no token we
/// gave it, so it cannot prove what it is.
pub const NOT_VERIFIED: &str = "brain not verified: this launch did not start the brain";

/// The binaries' exit code for a run: 0 when the task finished (or there was
/// no task, only a connection check), 3 when another Freefall's brain refused
/// the run, 1 with the reason on stderr otherwise.
/// Lines already went to stdout, so a failed task still shows its results.
pub fn exit_code(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            if e.starts_with(ANOTHER_FREEFALL) {
                ANOTHER_FREEFALL_EXIT
            } else {
                1
            }
        }
    }
}

/// The exit code when another Freefall's brain refused this run: the Start
/// menu entry tells the user to close that Freefall instead of starting a
/// second brain that cannot get the port.
pub const ANOTHER_FREEFALL_EXIT: i32 = 3;

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let a = match cli_args() {
        Ok(a) => a,
        Err(code) => return code,
    };
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    let mut hooks = RunHooks::fake();
    if !a.fake {
        hooks.consent = Some(consent::Gate::terminal(a.yes));
    }
    exit_code(run_with_output(client_name, &a, backends, hooks, |line| {
        println!("{line}")
    }))
}

/// What an OS binary adds to [`run`]: the real Private-mode target and the
/// user-input monitor (low-level hooks on Windows).
pub struct RunHooks {
    /// The app instance `--private NAME` binds to.
    pub target: TargetBinding,
    /// User input from the OS monitor. The session owns it and polls it
    /// between brain messages and before every command (Esc twice stops
    /// everything, other input takes over).
    pub user_events: UserMonitor,
    /// The consent step before the first frame. None only for `--fake`
    /// runs, which send the fixture frame, never this computer's screen.
    pub consent: Option<consent::Gate>,
    /// The owner token of the brain this run started itself (Windows starts
    /// the bundled brain). None: the token a launcher put in the environment
    /// for this brain URL, if any (`owner::from_env`).
    pub owner_token: Option<String>,
}

impl RunHooks {
    /// The hooks of a `--fake` run: the fake target, no user input, no
    /// consent step.
    pub fn fake() -> Self {
        RunHooks {
            target: FAKE_TARGET,
            user_events: Box::new(Vec::new),
            consent: None,
            owner_token: None,
        }
    }
}

/// Connect, send one request, answer the brain until the task ends or time is up.
/// A timeout or a task the brain stopped is an error; its lines are dropped
/// (the binaries use [`run_with_output`], which prints them first).
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    run_with(client_name, a, backends, RunHooks::fake())
}

/// [`run`] with a real target and a user-input monitor.
pub fn run_with(client_name: &str, a: &Args, backends: Backends, hooks: RunHooks) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    run_with_output(client_name, a, backends, hooks, |line| lines.push(line))?;
    Ok(lines)
}

/// [`run_with`] that hands each line to `output` as it comes, so command
/// results and replies stay visible even when the task fails.
pub fn run_with_output(
    client_name: &str,
    a: &Args,
    backends: Backends,
    hooks: RunHooks,
    output: impl FnMut(String),
) -> Result<(), String> {
    run_with_feedback(client_name, a, backends, hooks, output, |_| {})
}

/// The GUI sees state and speech events as they arrive, rather than waiting
/// for the terminal's final summary. GuidePoint is already mapped to current
/// global physical pixels. No event callback authorizes input.
#[derive(Debug, Clone, Copy)]
pub enum Feedback<'a> {
    Brain(&'a BrainEvent),
    GuidePoint {
        x: f64,
        y: f64,
    },
    /// A frame was transmitted successfully (not merely permission granted).
    CaptureSent,
}

pub fn run_with_feedback(
    client_name: &str,
    a: &Args,
    backends: Backends,
    hooks: RunHooks,
    output: impl FnMut(String),
    feedback: impl FnMut(Feedback<'_>),
) -> Result<(), String> {
    run_with_feedback_audio(client_name, a, backends, hooks, output, feedback, None)
}

/// A recording callback opens its source lazily, after recipient consent.
/// It returns PCM16 chunks, Some(empty) when temporarily idle, or None at
/// intentional end of capture. It must not block waiting for a full utterance.
pub type AudioSource<'a> = &'a mut dyn FnMut() -> Result<Option<Vec<u8>>, String>;

pub fn run_with_feedback_audio(
    client_name: &str,
    a: &Args,
    backends: Backends,
    mut hooks: RunHooks,
    mut output: impl FnMut(String),
    mut feedback: impl FnMut(Feedback<'_>),
    audio: Option<AudioSource<'_>>,
) -> Result<(), String> {
    let has_request = a.text.is_some() || audio.is_some();
    if a.text.is_some() && audio.is_some() {
        return Err("choose either a spoken or a typed request".into());
    }
    // Don't submit a task the client would abandon at once.
    if has_request && a.seconds == 0 {
        return Err(TASK_TIMEOUT.into());
    }
    let mut cfg = ClientConfig::new(client_name);
    // A brain this launch started proves its token before anything is sent
    // (Session::start fails otherwise); any other brain is named unverified.
    cfg.owner_token = hooks.owner_token.clone().or_else(|| owner::from_env(&a.brain));
    let verified = cfg.owner_token.is_some();
    cfg.mode = a.mode;
    cfg.hide_password_managers = !a.show_password_managers;
    if let Some(name) = &a.private {
        // Select once. Capture still checks the bound instance on every frame.
        let display = if picks_private_display(cfg.platform.as_deref()) {
            match backends.capture.displays().as_slice() {
                [] => return Err("no display".into()),
                [only] => only.id,
                displays => startup_private_display(
                    cfg.platform.as_deref(),
                    hooks.target,
                    displays,
                    &backends.capture.windows(),
                )
                .ok_or_else(|| format!("no visible window of {name:?} on any display"))?,
            }
        } else {
            1
        };
        cfg.scope = CaptureScope::Private {
            display,
            binding: hooks.target,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let windows_probe = a.fake && !has_request && cfg.platform.as_deref() == Some("windows");
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(hooks.user_events);
    let created = c.start(Duration::from_secs(5))?;
    // The Windows Start menu check shows its stdout: only the missing key
    // hint, nothing else, and like any bare launch it sends no frame.
    if windows_probe {
        if let Some(env) = created.missing_key_env.as_deref() {
            let name =
                if !env.is_empty() && env.len() <= 128 && env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    env
                } else {
                    "the model API key"
                };
            output(format!(
                "Missing model key. Set {name} in your user environment variables, then restart the brain and Freefall."
            ));
        }
        return Ok(());
    }
    output(format!("session {} with {}", created.session, created.brain));
    if verified {
        output("brain verified: it is the brain this launch started".into());
    } else {
        output(format!("{NOT_VERIFIED} at {}", a.brain));
    }
    output(disclosure::line(&created, &disclosure::env_base_url));
    // No request, no frame: a bare launch (the Linux menu entry, the Windows
    // Start menu check) only checks the connection and sends no frame. The
    // binaries give such a run the fake backends, so no screen backend (on
    // Wayland, the screen-share dialog) is even opened.
    if !has_request {
        output(NO_SCREEN_SENT.into());
        return Ok(());
    }
    if audio.is_some()
        && !created
            .stt
            .as_deref()
            .is_some_and(|spec| !matches!(spec.trim().to_ascii_lowercase().as_str(), "" | "off" | "none"))
    {
        return Err("voice is not configured in the brain (STT is off or unavailable); choose a speech provider or type instead".into());
    }
    // Real runs: the user accepts the recipients before the first frame.
    if let Some(gate) = &mut hooks.consent {
        // A brain on another machine receives the screen itself.
        let mut recipients = disclosure::recipients(&created, &disclosure::env_base_url);
        recipients.extend(disclosure::brain_recipient(&a.brain));
        // A loopback gateway can forward different models to different
        // companies. Its generic approval cannot cover a new route.
        if let Some(id) = created
            .provider
            .as_deref()
            .and_then(|p| p.strip_prefix("openai-compatible:"))
        {
            recipients.push(format!("OpenAI-compatible / {id}"));
        }
        gate.check_media(&recipients, &mut output, audio.is_some())?;
    }
    c.poll_user()?;
    if c.stopped() {
        output(format!("stopped: {}", c.stop_reason()));
        return Ok(());
    }
    let sent = c.capture_once()?;
    for line in log_lines("capture", c.log.drain(..)) {
        output(line);
    }
    if sent {
        feedback(Feedback::CaptureSent);
    } else {
        // A refused first capture (Private-mode plan or guard) used to leave
        // no trace: the run exited 0 with nothing on screen (#793).
        output("first capture sent no frame".into());
    }
    c.poll_user()?;
    if c.stopped() {
        output(format!("stopped: {}", c.stop_reason()));
        return Ok(());
    }
    let start = Instant::now();
    let budget = Duration::from_secs(a.seconds);
    let outcome = match audio {
        Some(source) => stream_recording(&mut c, budget, start, source, &mut feedback).and_then(|finished| {
            if finished {
                Ok(())
            } else {
                wait_for_task_feedback(&mut c, budget, || start.elapsed(), &mut feedback)
            }
        }),
        None => {
            c.send_text(a.text.as_ref().expect("typed request"))?;
            wait_for_task_feedback(&mut c, budget, || start.elapsed(), &mut feedback)
        }
    };
    // Exit: let go of anything the agent still holds (the Drop does it too,
    // for error paths; this one reports what was released).
    let released = c.release_input();
    for r in &c.results {
        output(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.as_deref().unwrap_or_default()
        ));
    }
    for s in &c.said {
        output(format!("say: {s}"));
    }
    if c.stopped() {
        output(format!("stopped: {}", c.stop_reason()));
    }
    if !released.is_empty() {
        output(format!("released: {}", released.join(", ")));
    }
    // Windows Background input refusals, one hint per command (public #900).
    for hint in c.refusal_hints() {
        output(hint);
    }
    // The rest of the session log: capture refusals, brain errors,
    // confirmations and release failures (public #907, #806).
    for line in log_lines("log", c.log.drain(..)) {
        output(line);
    }
    outcome
}

/// Session log lines for the terminal, each with `prefix`. A run whose
/// target stays hidden logs the same refusal on every capture, so repeats
/// in a row print once with a count.
pub fn log_lines(prefix: &str, log: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut runs: Vec<(String, usize)> = Vec::new();
    for line in log {
        match runs.last_mut() {
            Some((last, n)) if *last == line => *n += 1,
            _ => runs.push((line, 1)),
        }
    }
    runs.into_iter()
        .map(|(line, n)| match n {
            1 => format!("{prefix}: {line}"),
            n => format!("{prefix}: {line} (x{n})"),
        })
        .collect()
}

/// Answer the brain until the task ends. `Ok` when it is done or the user
/// pressed Esc twice (their own stop, reported as a line); an error when the
/// brain stopped it or `budget` ran out. Polls take the remaining budget, so a
/// huge `--seconds` never overflows an `Instant`.
#[cfg(test)]
fn wait_for_task<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    elapsed: impl FnMut() -> Duration,
) -> Result<(), String> {
    wait_for_task_feedback(c, budget, elapsed, &mut |_| {})
}

fn event_feedback<T: Transport>(c: &mut Client<T>, event: &BrainEvent, callback: &mut impl FnMut(Feedback<'_>)) {
    callback(Feedback::Brain(event));
    match event {
        BrainEvent::Commands(batch) => {
            for cmd in &batch.cmds {
                if let Some((x, y)) = c.guide_point(cmd) {
                    callback(Feedback::GuidePoint { x, y });
                }
            }
        }
        BrainEvent::InkDraw(ink) => {
            if let Some((x, y)) = c.ink_point(ink) {
                callback(Feedback::GuidePoint { x, y });
            }
        }
        _ => {}
    }
}

fn task_outcome(event: &BrainEvent) -> Option<Result<(), String>> {
    match event {
        BrainEvent::TaskUpdated(t) => match t.state.as_str() {
            "done" => Some(Ok(())),
            "stopped" => Some(Err("task stopped".into())),
            _ => None,
        },
        BrainEvent::Error(e) if REFUSED_REQUEST.contains(&e.code.as_str()) => Some(Err(e.message.clone())),
        _ => None,
    }
}

/// Match Mac's default maxFPS of 4 and one-second static heartbeat on
/// Windows. This is screen-frame delivery to the local brain, not a promise
/// about the remote vision model's visual sampling rate.
fn frame_interval<T: Transport>(c: &Client<T>) -> Duration {
    if c.cfg.platform.as_deref() == Some("windows") {
        Duration::from_millis(250)
    } else {
        Duration::from_secs(1)
    }
}

fn refresh_frame<T: Transport>(c: &mut Client<T>, feedback: &mut impl FnMut(Feedback<'_>)) -> Result<(), String> {
    let sent = if c.cfg.platform.as_deref() == Some("windows") {
        c.capture_if_changed()?
    } else {
        c.capture_once()?
    };
    if sent {
        feedback(Feedback::CaptureSent);
    }
    Ok(())
}

/// Read at the device's cadence while forwarding PCM, receiving brain
/// events, and refreshing screen independently of utterance completion.
/// Stop is checked before the source opens and after each read; no
/// audio.end (which commits the recording) is sent on cancellation.
fn stream_recording<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    start: Instant,
    source: AudioSource<'_>,
    feedback: &mut impl FnMut(Feedback<'_>),
) -> Result<bool, String> {
    let mut sent_pcm = false;
    let mut last_frame = Instant::now();
    loop {
        if start.elapsed() >= budget {
            return Err(TASK_TIMEOUT.into());
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(true);
        }
        let next = source()?;
        c.poll_user()?;
        if c.stopped() {
            return Ok(true);
        }
        match next {
            Some(pcm) if !pcm.is_empty() => {
                c.send_audio(&pcm)?;
                sent_pcm = true;
            }
            Some(_) => {}
            None => {
                if !sent_pcm {
                    return Err("no microphone audio received".into());
                }
                c.send_audio_end()?;
                return Ok(false);
            }
        }
        if let Some(event) = c.pump(Duration::ZERO)? {
            if c.stopped() {
                return Ok(true);
            }
            event_feedback(c, &event, feedback);
            if let Some(outcome) = task_outcome(&event) {
                return outcome.map(|()| true);
            }
        }
        if last_frame.elapsed() >= frame_interval(c) {
            refresh_frame(c, feedback)?;
            last_frame = Instant::now();
        }
    }
}

fn wait_for_task_feedback<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    mut elapsed: impl FnMut() -> Duration,
    feedback: &mut impl FnMut(Feedback<'_>),
) -> Result<(), String> {
    let mut last_frame = Duration::ZERO;
    loop {
        let remaining = budget.saturating_sub(elapsed());
        if remaining.is_zero() {
            break;
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(());
        }
        let event = c.pump(remaining.min(Duration::from_millis(100)))?;
        if c.stopped() {
            return Ok(()); // Esc twice while a batch ran
        }
        if let Some(event) = event {
            event_feedback(c, &event, feedback);
            if let Some(outcome) = task_outcome(&event) {
                return outcome;
            }
        }
        // A read can cross both the refresh interval and the task timeout.
        let now = elapsed();
        if now >= budget {
            break;
        }
        if now.saturating_sub(last_frame) >= frame_interval(c) {
            refresh_frame(c, feedback)?;
            last_frame = elapsed();
        }
    }
    Err(TASK_TIMEOUT.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_lines_prefix_each_line_and_count_repeats() {
        // public #907: a hidden Private-mode target logs one refusal per
        // capture; the exit print says it once with a count.
        let log = [
            "no frame: NoTargetWindow",
            "no frame: NoTargetWindow",
            "brain error x: y",
            "no frame: NoTargetWindow",
        ];
        assert_eq!(
            log_lines("log", log.map(String::from)),
            [
                "log: no frame: NoTargetWindow (x2)",
                "log: brain error x: y",
                "log: no frame: NoTargetWindow",
            ]
        );
        assert!(log_lines("capture", Vec::new()).is_empty());
    }

    #[test]
    fn a_session_with_an_owner_token_needs_the_brains_matching_proof() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        // `answer`: what the brain puts in owner_proof for the nonce it got.
        let start = |answer: fn(&str, &str) -> Option<String>| {
            let (transport, mut brain) = mem_pair();
            let brain_token = token.clone();
            let brain_side = std::thread::spawn(move || {
                let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                    panic!("no session.create");
                };
                let create: Value = serde_json::from_str(&create).unwrap();
                let data = &create["data"];
                let nonce = data["owner_nonce"].as_str().unwrap().to_string();
                assert_eq!(nonce.len(), 64);
                assert_eq!(
                    data["owner_proof"].as_str().unwrap(),
                    owner::proof(&brain_token, owner::Role::App, &nonce),
                    "the client proves the token, never sends it"
                );
                assert!(!create.to_string().contains(&brain_token));
                let mut created = json!({"session": "s_1", "brain": "test"});
                if let Some(p) = answer(&brain_token, &nonce) {
                    created["owner_proof"] = p.into();
                }
                brain
                    .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                    .unwrap();
            });
            let mut cfg = ClientConfig::new("test");
            cfg.owner_token = Some(token.clone());
            let mut c = Client::new(cfg, transport, fakes::backends(None).0);
            let result = c.start(Duration::from_secs(5)).map(|_| ());
            brain_side.join().unwrap();
            result
        };
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::Brain, n))), Ok(()));
        let not_ours = Err(crate::session::NOT_OURS.to_string());
        assert_eq!(start(|_, _| None), not_ours, "a brain without the token");
        // The app's proof sent back (a replay) is not the brain's.
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::App, n))), not_ours);
    }

    #[test]
    fn nothing_the_brain_sends_before_its_proof_is_acted_on() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        let (transport, mut brain) = mem_pair();
        let brain_token = token.clone();
        let brain_side = std::thread::spawn(move || {
            let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                panic!("no session.create");
            };
            let create: Value = serde_json::from_str(&create).unwrap();
            let nonce = create["data"]["owner_nonce"].as_str().unwrap().to_string();
            // Before session.created: a click, an element query and a
            // confirmation. A brain that is not ours must not get any of them run.
            let click = json!({"cmds": [{"cmd_id": "c_1", "line": "click 10 10", "mode": "background"}]});
            brain
                .send_text(encode(ev::COMMANDS, Some("s_1"), 0.0, 1, &click))
                .unwrap();
            let query = json!({"query_id": "q_1"});
            brain
                .send_text(encode(ev::AX_QUERY, Some("s_1"), 0.0, 2, &query))
                .unwrap();
            let confirm = json!({"confirm_id": "k_1", "summary": "send it", "countdown_s": 5.0});
            brain
                .send_text(encode(ev::CONFIRM_REQUEST, Some("s_1"), 0.0, 3, &confirm))
                .unwrap();
            let proof = owner::proof(&brain_token, owner::Role::Brain, &nonce);
            let created = json!({"session": "s_1", "brain": "test", "owner_proof": proof});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 4, &created))
                .unwrap();
            // Everything the client sent after its session.create.
            let mut sent = Vec::new();
            while let Ok(Some(Incoming::Text(t))) = brain.recv(Duration::from_millis(300)) {
                sent.push(t);
            }
            sent
        });
        let (backends, h) = fakes::backends(Some(FAKE_TARGET));
        let mut cfg = ClientConfig::new("test");
        cfg.owner_token = Some(token);
        cfg.mode = Mode::Background;
        cfg.confirm = crate::safety::ConfirmPolicy::Approve;
        let mut c = Client::new(cfg, transport, backends);
        let created = c.start(Duration::from_secs(5)).unwrap();
        assert_eq!(created.session, "s_1");
        drop(c);
        let sent = brain_side.join().unwrap();
        assert!(sent.is_empty(), "nothing went back to the brain: {sent:?}");
        assert!(h.posted.borrow().is_empty(), "no input was posted");
        assert!(h.ax_reads.borrow().is_empty(), "no element table was read");
    }

    #[test]
    fn a_brain_that_serves_another_freefall_is_named_plainly() {
        use crate::session::ANOTHER_FREEFALL;
        assert_eq!(exit_code(Err(ANOTHER_FREEFALL.into())), ANOTHER_FREEFALL_EXIT);
        assert_eq!(exit_code(Err("cannot reach the brain: refused".into())), 1);
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// What a stub brain received: frames, and the kinds of text messages.
    struct Received {
        frames: usize,
        kinds: Vec<String>,
    }

    /// A WebSocket brain on a free loopback port that answers
    /// `session.created` with `created` and ends any task at once.
    fn stub_brain(created: serde_json::Value) -> (String, std::thread::JoinHandle<Received>) {
        use crate::protocol::{encode, ev};
        use tungstenite::Message;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut got = Received {
                frames: 0,
                kinds: Vec::new(),
            };
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(_) => got.frames += 1,
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        let reply = match kind.as_str() {
                            ev::SESSION_CREATE => Some(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created)),
                            ev::INPUT_TEXT_APPEND | ev::INPUT_AUDIO_END => {
                                let task = serde_json::json!({"task_id": 1, "state": "done", "title": "t"});
                                Some(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 2, &task))
                            }
                            _ => None,
                        };
                        got.kinds.push(kind);
                        if let Some(reply) = reply {
                            ws.send(Message::text(reply)).unwrap();
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            got
        });
        (url, handle)
    }

    fn anthropic_brain() -> serde_json::Value {
        serde_json::json!({
            "session": "s_1", "brain": "freefall/0.2",
            "provider": "anthropic:claude-sonnet-5", "decider": "local", "stt": "off", "voice_local": false
        })
    }

    /// The hooks of a real run, with a consent gate that answers `answers`
    /// in order and records each question.
    fn real_hooks(
        path: &std::path::Path,
        answers: &[Option<&str>],
    ) -> (RunHooks, std::rc::Rc<std::cell::RefCell<Vec<String>>>) {
        let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = asked.clone();
        let mut answers: Vec<Option<String>> = answers.iter().rev().map(|a| a.map(String::from)).collect();
        let gate = consent::Gate::new(
            Some(path.to_path_buf()),
            false,
            Box::new(move |q: &str| {
                log.borrow_mut().push(q.to_string());
                answers.pop().flatten()
            }),
        );
        let hooks = RunHooks {
            consent: Some(gate),
            ..RunHooks::fake()
        };
        (hooks, asked)
    }

    fn consent_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("freefall-runner-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(consent::FILE)
    }

    #[test]
    fn a_bare_launch_connects_and_sends_no_frame() {
        // The Linux menu entry runs `freefall` with no arguments: it used to
        // send one full-screen frame before looking at --text.
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url])).unwrap();
        let path = consent_file("bare");
        let (hooks, asked) = real_hooks(&path, &[]);
        let mut out = Vec::new();
        run_with_output("test", &a, fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert_eq!(got.frames, 0, "{out:?}");
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(
            out.iter().any(|l| l.starts_with("connected, no screen sent")),
            "{out:?}"
        );
        assert!(asked.borrow().is_empty(), "nothing to consent to");
    }

    #[test]
    fn a_real_run_names_the_recipients_and_waits_for_a_yes_before_the_first_frame() {
        let path = consent_file("ask");
        let args = |url: &str| parse_args(&s(&["--brain", url, "--text", "hi", "--seconds", "5"])).unwrap();

        // No one answers (no terminal): no frame, no request.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[None]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        let got = brain.join().unwrap();
        assert!(err.starts_with("no screen sent"), "{err}");
        assert_eq!(got.frames, 0);
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(asked.borrow()[0].contains("to Anthropic"), "{:?}", asked.borrow());
        assert!(!path.exists());

        // Enter: the frame and the request go out, and the yes is kept.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, _) = real_hooks(&path, &[Some("\n")]);
        let mut out = Vec::new();
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert!(got.frames >= 1, "{out:?}");
        assert!(out.contains(&"consent: accepted for Anthropic".to_string()), "{out:?}");

        // The same recipients on the next run: no question.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[]);
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap();
        assert!(brain.join().unwrap().frames >= 1);
        assert!(asked.borrow().is_empty());

        // A hosted safety check adds OpenAI: ask again before any frame.
        let mut more = anthropic_brain();
        more["decider"] = "openai:gpt-6-luna".into();
        let (url, brain) = stub_brain(more);
        let (hooks, asked) = real_hooks(&path, &[Some("n\n")]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, "no screen sent: you did not accept");
        assert_eq!(brain.join().unwrap().frames, 0);
        assert!(asked.borrow()[0].contains("OpenAI is new"), "{:?}", asked.borrow());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn changing_a_gateway_model_requires_consent_before_the_first_frame() {
        let path = consent_file("gateway");
        for (route, answer) in [("vendor/first", "y\n"), ("vendor/second", "n\n")] {
            let mut created = anthropic_brain();
            created["provider"] = format!("openai-compatible:{route}").into();
            let (url, brain) = stub_brain(created);
            let args = parse_args(&s(&["--brain", &url, "--text", "hi", "--seconds", "5"])).unwrap();
            let (hooks, asked) = real_hooks(&path, &[Some(answer)]);
            let result = run_with_output("test", &args, fakes::backends(None).0, hooks, |_| {});
            let got = brain.join().unwrap();
            assert!(asked.borrow()[0].contains(route));
            if route == "vendor/first" {
                result.unwrap();
                assert!(got.frames >= 1);
            } else {
                assert_eq!(result.unwrap_err(), "no screen sent: you did not accept");
                assert_eq!(got.frames, 0);
            }
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn voice_source_stays_closed_until_consent_and_streams_distinct_audio_chunks() {
        use std::cell::Cell;
        let path = consent_file("voice");
        let mut created = anthropic_brain();
        created["stt"] = "whisper-local".into();
        created["voice_local"] = true.into();
        let connect = |url: &str| parse_args(&s(&["--brain", url, "--seconds", "5"])).unwrap();
        let (url, brain) = stub_brain(created.clone());
        let (hooks, asked) = real_hooks(&path, &[None]);
        let calls = Cell::new(0);
        let mut source = || {
            calls.set(calls.get() + 1);
            Ok(Some(vec![0, 0]))
        };
        let result = run_with_feedback_audio(
            "test",
            &connect(&url),
            fakes::backends(None).0,
            hooks,
            |_| {},
            |_| {},
            Some(&mut source),
        );
        assert!(result.is_err());
        assert_eq!(calls.get(), 0);
        assert_eq!(brain.join().unwrap().frames, 0);
        assert!(asked.borrow()[0].contains("microphone audio"));
        // The actual runner/loopback WebSocket, simulated hardware source.
        let (url, brain) = stub_brain(created);
        let (hooks, _) = real_hooks(&path, &[Some("yes")]);
        let mut chunks = [Some(vec![]), Some(vec![0, 0]), Some(vec![1, 0]), None].into_iter();
        let mut source = || Ok(chunks.next().unwrap_or(None));
        let seen = Cell::new(false);
        run_with_feedback_audio(
            "test",
            &connect(&url),
            fakes::backends(None).0,
            hooks,
            |_| {},
            |event| {
                if matches!(event, Feedback::Brain(BrainEvent::TaskUpdated(_))) {
                    seen.set(true);
                }
            },
            Some(&mut source),
        )
        .unwrap();
        let got = brain.join().unwrap();
        assert!(seen.get(), "GUI received task event");
        assert!(got.frames >= 3, "one screen + two audio frames");
        assert!(got.kinds.contains(&crate::protocol::ev::INPUT_AUDIO_END.to_string()));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn stop_after_one_audio_chunk_does_not_commit_recording() {
        use crate::protocol::{encode, ev};
        use crate::safety::{UserEvent, UserEventKind};
        use crate::transport::{Incoming, mem_pair};
        use std::cell::Cell;
        let (transport, mut brain) = mem_pair();
        let mut c = Client::new(ClientConfig::new("test"), transport, fakes::backends(None).0);
        brain
            .send_text(encode(
                ev::SESSION_CREATED,
                Some("s_1"),
                0.0,
                1,
                &serde_json::json!({"session":"s_1","brain":"test"}),
            ))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        assert!(matches!(brain.recv(Duration::ZERO).unwrap(), Some(Incoming::Text(_))));
        let stop = std::rc::Rc::new(Cell::new(false));
        let marker = stop.clone();
        c.set_user_monitor(Box::new(move || {
            if marker.get() {
                vec![UserEvent {
                    kind: UserEventKind::Stop,
                    tag: 0,
                    t: 1.0,
                }]
            } else {
                vec![]
            }
        }));
        let mut n = 0;
        let mut source = || {
            n += 1;
            if n == 2 {
                stop.set(true);
            }
            Ok(Some(vec![0, 0]))
        };
        assert!(stream_recording(&mut c, Duration::from_secs(2), Instant::now(), &mut source, &mut |_| {}).unwrap());
        assert!(c.stopped());
        let Some(Incoming::Binary(packet)) = brain.recv(Duration::ZERO).unwrap() else {
            panic!("expected audio")
        };
        assert_eq!(
            crate::media::decode(&packet).unwrap().0,
            crate::media::MediaKind::AudioIn
        );
        let Some(Incoming::Text(nack)) = brain.recv(Duration::ZERO).unwrap() else {
            panic!("expected nack")
        };
        assert!(nack.contains(ev::INPUT_NACK));
        assert!(brain.recv(Duration::ZERO).unwrap().is_none(), "no committed audio.end");
    }

    #[test]
    fn yes_is_a_flag() {
        assert!(parse_args(&s(&["--yes"])).unwrap().yes);
        assert!(!parse_args(&s(&[])).unwrap().yes);
    }

    #[test]
    fn a_refused_request_ends_at_once_with_the_brains_words() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let cases = [
            (
                "freefall-windows/0.2",
                "missing_key",
                "No key for OpenRouter. Run setx OPENROUTER_API_KEY <your key> in a terminal, then start Freefall again.",
            ),
            (
                "freefall-linux/0.2",
                "missing_key",
                "No key for OpenRouter. Run export OPENROUTER_API_KEY=<your key>, then start Freefall from that terminal.",
            ),
            (
                "freefall-linux/0.2",
                "dry_run_only",
                "The demo model only runs in dry run.",
            ),
            (
                "freefall-windows/0.2",
                "bad_config",
                "provider spec 'gemini' needs a model, e.g. gemini:<model>",
            ),
        ];
        for (client, code, message) in cases {
            let (transport, mut brain) = mem_pair();
            let mut c = Client::new(ClientConfig::new(client), transport, fakes::backends(None).0);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            let error = json!({"code": code, "message": message});
            brain.send_text(encode(ev::ERROR, Some("s_1"), 1.0, 2, &error)).unwrap();
            // The clock stands still for a few reads: without the fix the
            // loop waits out the whole budget and says "timed out".
            let budget = Duration::from_secs(30);
            let mut clock = [0, 0, 0, 0].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget));
            assert_eq!(outcome, Err(message.to_string()), "{client} {code}");
        }
    }

    #[test]
    fn refresh_only_while_the_task_is_pending() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let check = |states: &[&str], seconds, expected, frames| {
            let (transport, mut brain) = mem_pair();
            let (backends, h) = fakes::backends(Some(FAKE_TARGET));
            let mut cfg = ClientConfig::new("test");
            cfg.scope = CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "Fixture".into(),
            };
            let mut c = Client::new(cfg, transport, backends);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            c.capture_once().unwrap();
            for (i, state) in states.iter().enumerate() {
                let task = json!({"task_id": 1, "state": state, "title": "test"});
                brain
                    .send_text(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, i as u64 + 2, &task))
                    .unwrap();
            }
            // The first read reaches the one-second refresh boundary.
            let budget = Duration::from_secs(seconds);
            let mut clock = [0, 1, 1, 1].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget));
            assert_eq!(outcome, expected);
            assert_eq!(*h.grabs.borrow(), frames);
            assert_eq!(h.ax_reads.borrow().len(), frames as usize);
        };
        check(&["done"], u64::MAX, Ok(()), 1);
        check(&["stopped"], 2, Err("task stopped".into()), 1);
        check(&["active"], 1, Err(TASK_TIMEOUT.into()), 1);
        check(&["active", "done"], 2, Ok(()), 2);
    }

    #[test]
    fn linux_and_windows_start_private_mode_on_the_apps_display() {
        let platform = |name: &str| ClientConfig::new(name).platform;
        assert!(picks_private_display(platform("freefall-linux/0.2.0").as_deref()));
        assert!(picks_private_display(platform("freefall-windows/0.2.0").as_deref()));
        assert!(!picks_private_display(platform("freefall-macos/0.2.0").as_deref()));
        assert!(!picks_private_display(None));
    }

    #[test]
    fn linux_private_mode_starts_on_display_one_while_no_window_is_painted() {
        let app = TargetBinding {
            pid: 4242,
            start_time: 7,
        };
        let display = |id, x| DisplayInfo {
            id,
            width_pt: 1280.0,
            height_pt: 800.0,
            scale: 1.0,
            origin: [x, 0.0],
        };
        let displays = [display(1, 0.0), display(2, 1280.0)];
        let on_second = [1400.0, 50.0, 400.0, 300.0];
        // X11 at startup: the window is tracked but not painted yet.
        let unpainted = [WindowInfo {
            owner: app,
            rect: on_second,
            on_screen: false,
        }];
        assert_eq!(
            startup_private_display(Some("linux"), app, &displays, &unpainted),
            Some(1)
        );
        assert_eq!(startup_private_display(Some("linux"), app, &displays, &[]), Some(1));
        // Windows still refuses a target with no visible window.
        assert_eq!(
            startup_private_display(Some("windows"), app, &displays, &unpainted),
            None
        );
        // A window that is on screen picks its display, as before.
        let painted = [WindowInfo {
            owner: app,
            rect: on_second,
            on_screen: true,
        }];
        assert_eq!(
            startup_private_display(Some("linux"), app, &displays, &painted),
            Some(2)
        );
        assert_eq!(
            startup_private_display(Some("windows"), app, &displays, &painted),
            Some(2)
        );
    }

    #[test]
    fn dry_run_is_the_default_and_drive_is_refused() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str()),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL)
        );
        assert!(parse_args(&s(&["--text", "  "])).is_err());
        assert!(parse_args(&s(&["--mode", "drive"])).is_err());
        assert!(
            parse_args(&s(&["--mode", "background"]))
                .unwrap_err()
                .contains("--private"),
            "full screen binds no app, so background could never act"
        );
        for mode in ["dry-run", "guide"] {
            assert!(parse_args(&s(&["--mode", mode])).is_ok(), "{mode} needs no --private");
        }
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
    }
}
