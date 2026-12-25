//! Bridge from an explicit GUI task to the existing consent, model and input
//! gates. This module runs on the session worker, not the window thread.
use super::native::bounded;
use crate::hud::Phase;
use crate::win::{monitor, voice};
use freefall_client_core::consent::Gate;
use freefall_client_core::protocol::{BrainEvent, Mode};
use freefall_client_core::runner::{self, Args, FAKE_TARGET, Feedback, RunHooks};
use freefall_client_core::safety::{UserEvent, UserEventKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

#[derive(Debug)]
pub(super) enum WorkerEvent {
    Output(String),
    Phase(Phase, String),
    Caption(String),
    Point(f64, f64),
    Mic(bool),
    CaptureSent,
    Consent {
        question: String,
        answer: mpsc::SyncSender<bool>,
    },
    Finished(Result<(), String>),
}

fn gui_gate(a: &Args, talk: bool, cancelled: Arc<AtomicBool>, tx: mpsc::SyncSender<WorkerEvent>) -> Gate {
    let scope = match &a.private {
        Some(name) => format!("Only the windows of {name} (Private mode)"),
        None => "Full screen (primary display 1)".to_string(),
    };
    let shown_scope = scope.clone();
    let mic = if talk {
        "\nMicrophone: audio will be recorded only after you accept and until Finish speech or Stop. It may be sent to the named speech service."
    } else {
        "\nMicrophone: off for this typed request."
    };
    Gate::new(
        freefall_client_core::consent::default_path(),
        false,
        Box::new(move |question| {
            // This is a user-initiated *local* dialog before first capture;
            // the task worker is not polling commands and cannot approve it.
            if cancelled.load(Ordering::Acquire) || monitor::stop_requested() {
                return Some("n".into());
            }
            let explanation = question.split("Press Enter to accept").next().unwrap_or(question);
            let explanation = format!("Capture scope: {shown_scope}.{mic}\n\n{explanation}\n\nChoose Yes to continue, or No to keep your screen and microphone private.");
            let (answer, rx) = mpsc::sync_channel(1);
            if tx.send(WorkerEvent::Consent { question: explanation, answer }).is_err() {
                return Some("n".into());
            }
            loop {
                if cancelled.load(Ordering::Acquire) || monitor::stop_requested() { return Some("n".into()); }
                match rx.recv_timeout(std::time::Duration::from_millis(50)) {
                    Ok(allow) => return Some(if allow && !cancelled.load(Ordering::Acquire) && !monitor::stop_requested() { "yes" } else { "n" }.into()),
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Some("n".into()),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        }),
    )
    .sharing(format!("Freefall is sharing {scope} with the brain at {} until this run ends. Windows draws the capture border. Use Stop on the companion, or press Esc twice. The keyboard shortcut may be unavailable while an administrator window has focus; use the companion’s Stop control.", a.brain))
}

fn phase_for_label(label: &str) -> Phase {
    match label {
        "Thinking" => Phase::Thinking,
        "Working" => Phase::Working,
        "Waiting for you" | "Paused" => Phase::Waiting,
        // A provider's Listening label is not evidence the microphone has
        // opened. Only MicCapture's own event sets the microphone indicator.
        _ => Phase::Sharing,
    }
}

/// The actual packaged GUI runs the same client core and Windows backends as
/// the CLI; no shell interpolation of the user's text or target.
pub(super) fn run_task(
    args: Args,
    talk: bool,
    stop: Arc<AtomicBool>,
    mic_stop: Arc<AtomicBool>,
    tx: &mpsc::SyncSender<WorkerEvent>,
) -> Result<(), String> {
    let notify = |event| {
        let _ = tx.try_send(event);
    };
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let ensured = crate::brain::ensure(&args.brain, &exe, crate::brain::START_WAIT)?;
    let mut started = ensured.started;
    if let Some(brain) = &started {
        for note in brain.notes() {
            notify(WorkerEvent::Output(format!("brain: {note}")));
        }
    }
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let a = Args {
        brain: ensured.url,
        ..args
    };
    crate::win::init()?;
    let target = a.private.as_deref().map(crate::win::find_target).transpose()?;
    // A manually installed/started brain must be explicitly allowed by the
    // same disclosure gate as the CLI; no hosted keys are inferred here.
    let backends = crate::win::backends(target, a.mode == Mode::Background)?;
    let raw_monitor = monitor::Monitor::start()?;
    let local_stop = stop.clone();
    let local_cancel_for_audio = stop.clone();
    let hooks = RunHooks {
        target: target.unwrap_or(FAKE_TARGET),
        user_events: Box::new(move || {
            let mut events = raw_monitor.drain();
            if local_stop.load(Ordering::Acquire) {
                events.push(UserEvent {
                    kind: UserEventKind::Stop,
                    tag: 0,
                    t: 0.0,
                });
            }
            events
        }),
        consent: Some(gui_gate(&a, talk, stop, tx.clone())),
        owner_token: ensured.owner_token,
    };
    let output = |line: String| {
        if line.starts_with("Freefall is sharing ") {
            notify(WorkerEvent::Phase(
                Phase::Sharing,
                "Sharing approved · Esc twice to stop".into(),
            ));
        }
        notify(WorkerEvent::Output(bounded(&line, 1_500)));
    };
    let feedback = |event: Feedback<'_>| match event {
        Feedback::Brain(BrainEvent::Label(label)) => {
            notify(WorkerEvent::Phase(
                phase_for_label(&label.label),
                label.detail.clone().unwrap_or_default(),
            ));
        }
        Feedback::Brain(BrainEvent::Say(say)) => notify(WorkerEvent::Caption(bounded(&say.text, 4_000))),
        Feedback::Brain(BrainEvent::Error(error)) => {
            notify(WorkerEvent::Phase(Phase::Error, bounded(&error.message, 1_000)))
        }
        Feedback::Brain(BrainEvent::ConfirmRequest(_)) => notify(WorkerEvent::Phase(
            Phase::Waiting,
            "Sensitive action blocked by this Windows client".into(),
        )),
        Feedback::GuidePoint { x, y } => notify(WorkerEvent::Point(x, y)),
        Feedback::CaptureSent => notify(WorkerEvent::CaptureSent),
        _ => {}
    };

    let mut mic = voice::MicCapture::new();
    let mut was_recording = false;
    let result = {
        let mut audio = || {
            let chunk = mic.next_chunk(&mic_stop, &local_cancel_for_audio);
            let recording = mic.is_recording();
            if recording != was_recording {
                // State transitions must not disappear if provider feedback
                // briefly filled the bounded queue.
                let _ = tx.send(WorkerEvent::Mic(recording));
                was_recording = recording;
            }
            chunk
        };
        runner::run_with_feedback_audio(
            crate::CLIENT_NAME,
            &a,
            backends,
            hooks,
            output,
            feedback,
            talk.then_some(&mut audio as &mut dyn FnMut() -> Result<Option<Vec<u8>>, String>),
        )
    };
    drop(mic);
    if was_recording {
        let _ = tx.send(WorkerEvent::Mic(false));
    }
    match &mut started {
        Some(brain) => result.map_err(|e| match brain.exited() {
            Some(why) => format!("{e}\n{why}"),
            None => e,
        }),
        None => result.map_err(crate::explain),
    }
}
