# Windows speech path

The Windows GUI's optional **Talk** path uses the bundled Freefall brain and
the existing authenticated session, not an external dictation app. It is a
push-to-talk-like explicit start/finish control. Unlike the Mac client, this
first migration does not yet implement a global hold-to-speak hotkey,
Windows-native offline language recognition or Live full-duplex audio.

## Data and thread flow

- The GUI starts a real task, names its capture scope and hosted recipients,
  and obtains consent. No recording device opens before that gate. Talk
  prepares the connection; the UI distinguishes preparation from recording.
- `clients/windows/src/win/voice.rs` owns the default Windows microphone
  via the system WinMM input API. It starts lazily after consent. No model,
  audio driver, external Hex/Ollama instance or user-level dependency is
  downloaded. A missing/default device, denied microphone access or
  unsupported format is reported instead of generating pretend audio.
- A dedicated microphone worker, independent of capture and rendering,
  owns four pinned 50 ms buffers. The OS callback publishes a completed
  buffer with an atomic flag; it does not allocate or call WinMM.
  Each chunk is mono, little-endian signed PCM16 at 24,000 Hz (2,400 bytes
  for 50 ms). A bounded 40-chunk channel (up to 96 KB, 2 seconds) passes
  chunks to the session worker. A full queue or exhausted device buffers
  abort the request instead of quietly dropping words.
- `clients/core/src/session.rs` packages authorized chunks as existing
  media kind 2 with a separate sequence counter. Explicit finishing drains
  the tail and emits existing `input.audio.end`. A GUI pointer is on the
  talk control, so this path does not supply a pointer location as a
  supposed action target. Text requests retain their existing contract.
- Stop/cancel, timeout above 119 seconds, capture/connection errors,
  disconnect or device errors discard the recording's unsent chunks and
  close the microphone. Cancel does not send the speech-commit event.
  The existing brain may process chunks already received to prepare
  transcription; cancellation does not retract data already delivered.
  No audio content is written to a file or log by this client.

The planner and STT engine remain the brain's current configured providers.
An explicitly configured supported STT is required for voice; it must be
shown in consent. Typical Windows privacy setting: **Settings > Privacy &
security > Microphone > Let desktop apps access your microphone**. No
elevation or permission bypass is needed. Text continues to work if speech
is unavailable.

## Evidence and remaining verification

Portable client test
`session::tests::microphone_wire_uses_existing_media_and_explicit_end`
checks the binary kind, payload, sequence, rejection of malformed chunks and
no active-session sends, explicit end event, and rejection after Stop.
The native module includes WinMM structure/format and no-device tests for
cancel/finish before start. They can run on Windows without a live mic. A
Windows-target compilation alone does **not** establish that a microphone,
driver, transcriber or cloud API works.

For a real Windows acceptance run, use an authorized configuration and a
synthetic phrase in Mandarin. Observe the actual OS recording indicator,
successful transcript plus result, then separately test Cancel while
speaking, Finish before the device opens, microphone denied/unplugged,
disconnect while speaking, and a slow capture path. Check silence after
Cancel and no action based on an unsubmitted recording. Measure
mic-start → first PCM, finish → transcript, and transcript → first actual
result, separately. Compare these with the Mac path on the same provider;
do not count a synthetic protocol test as an audio or model measurement.

WinMM is a small compatibility-first path; WASAPI shared-mode capture,
device selection/resampling, native STT and full-duplex Live remain future
items if the user requires exact Mac parity.

## Live parity: next implementation (not enabled)

Freefall's existing Python brain already contains real Live backends
(`src/freefall/live/{gemini,openai,qwen,interactions}.py`).
Implement them through the existing brain session rather than adding a
second provider connection in the Windows GUI. The contract is
`protocol/freefall-protocol.v1.json`, reference behavior in Mac
`FreefallClient/ClientSession.swift` and `FreefallApp/AppState.swift`.

1. Add a **separate explicit Live mode**; do not turn Talk into always-on
   recording or enable at startup. Pin the intended provider/model and
   display every recipient that can receive microphone, screen frames,
   grounding frames or text. Current `SessionCreated` exposes
   `provider, decider, stt, voice_local` but not the configured
   `live_provider` or optional `grounder` used by the Live resolver.
   Add authenticated effective configuration disclosure (including
   recipient/base URL for non-loopback destinations), or first restrict
   Live to a known single recipient with the optional grounder disabled
   and explicit user consent. Never hide a configured additional service,
   default to an unknown provider or reuse a prior text-only approval.
   Enforce `voice_local`/local STT restriction (the brain already does).
2. Send `live.start` with `provider` and `speak: false` initially.
   Wait for `live.state {on: true, provider, fps, audio_rate}`. For
   a refusal or unexpected provider/rate, do not open the microphone.
   The brain may use same-company fallbacks; it must never silently
   switch to a different company.
3. Rust client `BrainEvent` presently drops Live event payloads as
   `Other`; add typed variants using `clients/protocol/src/brain.rs`'s
   `LiveState`, `LiveTranscript` and `LiveActivity` from the existing
   schema. Surface negotiated state and role/finality in HUD. Stream
   PCM16 (kind 2, rate per handshake) continuously **only** while Live is
   active and explicitly authorized; stream fresh screen frames at
   negotiated/capped `fps` via separate capture scheduling. The current
   one-shot PTT runner's 1 Hz JPEG heartbeat cannot be sold as
   negotiated high-rate video. Frame capture rates and actual provider
   ingestion rates are separate metrics.
4. Live input has no `input.audio.end`; on Stop, dismiss, microphone
   permission loss, focus/scope violation, provider error or network
   disconnect, close the local device immediately, block stale actions
   and send `live.stop {}` where possible. Await the matching
   `live.state {on:false}` or disconnect; don't leave a remote session
   running. `live.activity {who, active, interrupted?}` represents
   barge-in; honor its interruption and existing input arbitration.
   TTS playback (media kind 3) is not implemented by Rust clients and
   must remain off until explicitly integrated with its own bounded
   queue, mute/cancel and audio-device tests.
5. Test refusal before audio/frame (recipient denied, unconfigured
   provider, local-STT conflict), handshake and media through
   `fake-live` as a clearly synthetic protocol test. Recheck actual
   authorized provider in a randomized, harmless fixture, measure
   start-to-first frame/chunk, model-readable frame changes and action
   before speech ends. A mocked transcript or streamed SSE text
   response is not live multimodal acceptance.

This deliberately leaves Live disabled on Windows in this migration.
Completing consent and session lifecycle first is more important than
a control that looks connected while sending to undisclosed services.
