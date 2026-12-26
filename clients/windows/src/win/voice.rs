//! Native push-to-talk microphone, using Windows' WinMM mapper. The session
//! worker owns this object, which does not open a device until the first
//! post-consent poll. No helper, audio file, model download or UI-thread work.
//! PCM16 little endian, 24 kHz mono is the existing brain media contract.

use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::{self, size_of};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const SAMPLE_RATE: u32 = 24_000;
const CHUNK_BYTES: usize = 2_400; // 50 ms
const BUFFER_COUNT: usize = 4; // at most 200 ms queued locally
const MAX_TALK: Duration = Duration::from_secs(119); // below the brain's 120 s cap
const CALLBACK_FUNCTION: u32 = 0x0003_0000;
const WIM_DATA: u32 = 0x03C0;

type Handle = *mut c_void;

#[repr(C, packed(1))]
struct WaveFormat {
    format: u16,
    channels: u16,
    samples_per_sec: u32,
    avg_bytes_per_sec: u32,
    block_align: u16,
    bits_per_sample: u16,
    extra_size: u16,
}

#[repr(C)]
struct WaveHdr {
    data: *mut u8,
    buffer_len: u32,
    bytes_recorded: u32,
    user: usize,
    flags: u32,
    loops: u32,
    next: *mut WaveHdr,
    reserved: usize,
}

// WinMM is part of Windows, including 10/11. Its legacy input mapper handles
// the user's default recording device and PCM conversion if the driver can
// supply this format. Unsupported formats are an explicit error.
#[link(name = "winmm")]
unsafe extern "system" {
    fn waveInOpen(
        wave: *mut Handle,
        device: u32,
        format: *const WaveFormat,
        callback: usize,
        instance: usize,
        flags: u32,
    ) -> u32;
    fn waveInPrepareHeader(wave: Handle, header: *mut WaveHdr, size: u32) -> u32;
    fn waveInAddBuffer(wave: Handle, header: *mut WaveHdr, size: u32) -> u32;
    fn waveInStart(wave: Handle) -> u32;
    fn waveInReset(wave: Handle) -> u32;
    fn waveInUnprepareHeader(wave: Handle, header: *mut WaveHdr, size: u32) -> u32;
    fn waveInClose(wave: Handle) -> u32;
}

const HEADER_SIZE: u32 = size_of::<WaveHdr>() as u32;

fn check(code: u32, operation: &str) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!(
            "{operation} failed (WinMM error {code}). Check your default recording device and Settings > Privacy & security > Microphone > Let desktop apps access your microphone."
        ))
    }
}

/// WinMM calls this after completing its write to a buffer. The release
/// store publishes those writes to the session worker. No WinMM calls or
/// allocation on this callback thread (doing so can deadlock the driver).
unsafe extern "system" fn data_ready(_: Handle, msg: u32, _: usize, param: usize, _: usize) {
    if msg == WIM_DATA && param != 0 {
        // SAFETY: WinMM supplies the pinned header passed to waveInAddBuffer;
        // its user pointer refers to the pinned flag in the same buffer.
        unsafe {
            let flag = (*(param as *const WaveHdr)).user as *const AtomicBool;
            if !flag.is_null() {
                (*flag).store(true, Ordering::Release);
            }
        }
    }
}

struct Buffer {
    // Boxed allocations stay at fixed addresses while the OS owns their raw
    // pointers. Do not read them until the API returns this header as done.
    data: Box<UnsafeCell<[u8; CHUNK_BYTES]>>,
    header: Box<UnsafeCell<WaveHdr>>,
    done: Box<AtomicBool>,
    prepared: bool,
}

impl Buffer {
    fn new() -> Self {
        let data = Box::new(UnsafeCell::new([0; CHUNK_BYTES]));
        let done = Box::new(AtomicBool::new(false));
        let header = Box::new(UnsafeCell::new(WaveHdr {
            data: data.get().cast::<u8>(),
            buffer_len: CHUNK_BYTES as u32,
            bytes_recorded: 0,
            user: (&*done as *const AtomicBool) as usize,
            flags: 0,
            loops: 0,
            next: ptr::null_mut(),
            reserved: 0,
        }));
        Self {
            data,
            header,
            done,
            prepared: false,
        }
    }

    fn done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

struct Recorder {
    wave: Handle,
    buffers: Vec<Buffer>,
    pending: VecDeque<usize>,
    started: Instant,
    finishing: Option<Instant>,
}

impl Recorder {
    fn open() -> Result<Self, String> {
        let mut wave = ptr::null_mut();
        let fmt = WaveFormat {
            format: 1, // WAVE_FORMAT_PCM
            channels: 1,
            samples_per_sec: SAMPLE_RATE,
            avg_bytes_per_sec: SAMPLE_RATE * 2,
            block_align: 2,
            bits_per_sample: 16,
            extra_size: 0,
        };
        // SAFETY: valid out pointer and format, WAVE_MAPPER, callback returns only an atomic flag.
        check(
            unsafe {
                waveInOpen(
                    &mut wave,
                    u32::MAX,
                    &fmt,
                    data_ready as *const () as usize,
                    0,
                    CALLBACK_FUNCTION,
                )
            },
            "Opening microphone",
        )?;
        let mut rec = Self {
            wave,
            buffers: Vec::with_capacity(BUFFER_COUNT),
            pending: VecDeque::new(),
            started: Instant::now(),
            finishing: None,
        };
        for i in 0..BUFFER_COUNT {
            rec.buffers.push(Buffer::new());
            let b = &mut rec.buffers[i];
            // SAFETY: prepared header/data stay pinned until cleanup.
            check(
                unsafe { waveInPrepareHeader(wave, b.header.get(), HEADER_SIZE) },
                "Preparing microphone",
            )?;
            b.prepared = true;
            check(
                unsafe { waveInAddBuffer(wave, b.header.get(), HEADER_SIZE) },
                "Queueing microphone buffer",
            )?;
            rec.pending.push_back(i);
        }
        // SAFETY: opened handle, queued buffers, worker is sole API caller.
        check(unsafe { waveInStart(wave) }, "Starting microphone")?;
        rec.started = Instant::now();
        Ok(rec)
    }

    fn finish(&mut self) -> Result<(), String> {
        if self.finishing.is_none() {
            // SAFETY: valid device; reset stops capture and returns pending
            // headers, including the currently partially recorded buffer.
            check(unsafe { waveInReset(self.wave) }, "Stopping microphone")?;
            self.finishing = Some(Instant::now());
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<Option<Vec<u8>>, String> {
        let Some(&i) = self.pending.front() else {
            return Ok(None);
        };
        let b = &mut self.buffers[i];
        if !b.done() {
            if self
                .finishing
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(500))
            {
                return Err("Microphone driver did not return a buffer after reset".into());
            }
            thread::sleep(Duration::from_millis(10));
            return Ok(Some(Vec::new())); // idle; let session poll Stop/network
        }
        self.pending.pop_front();
        // SAFETY: the driver completion callback has published the returned header and bytes.
        let len = unsafe { (*b.header.get()).bytes_recorded } as usize;
        if len > CHUNK_BYTES || len % 2 != 0 {
            return Err("Microphone returned an invalid PCM16 buffer".into());
        }
        let pcm = unsafe { (&*b.data.get())[..len].to_vec() };
        if self.finishing.is_none() {
            // Re-use prepared header, preserving its flags; the API resets the
            // recorded length. No allocation is transferred to the driver anew.
            b.done.store(false, Ordering::Relaxed);
            check(
                unsafe { waveInAddBuffer(self.wave, b.header.get(), HEADER_SIZE) },
                "Requeueing microphone",
            )?;
            self.pending.push_back(i);
        }
        Ok(Some(pcm))
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // SAFETY: the worker alone owns the opened handle. Reset first, then
        // unprepare each successful prepare, before releasing any memory.
        // A defective driver may refuse to return a header. Leak that buffer
        // rather than free memory it could still write; no further mic starts
        // are attempted by this object.
        unsafe {
            let _ = waveInReset(self.wave);
            let mut clean = true;
            for b in &self.buffers {
                if b.prepared && waveInUnprepareHeader(self.wave, b.header.get(), HEADER_SIZE) != 0 {
                    clean = false;
                }
            }
            if waveInClose(self.wave) != 0 || !clean {
                mem::forget(mem::take(&mut self.buffers));
            }
        }
    }
}

/// One explicit speech recording. Constructing or cancelling before the
/// first poll touches no recording devices; only call `next_chunk` after
/// the recipient consent gate succeeds. The producer owns the device and
/// can stop it even if the separate session worker is blocked on a frame.
#[derive(Default)]
pub struct MicCapture {
    producer: Option<Producer>,
    ended: bool,
}

const CHANNEL_CHUNKS: usize = 40; // at most 2 seconds / 96 KB in transit

struct Producer {
    rx: mpsc::Receiver<Vec<u8>>,
    recording: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Producer {
    fn drop(&mut self) {
        // In a normal session termination, reset/unprepare/close finishes
        // here. The device worker never blocks on a full channel.
        self.shutdown.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn record(
    tx: mpsc::SyncSender<Vec<u8>>,
    recording: &AtomicBool,
    stop: &AtomicBool,
    cancel: &AtomicBool,
    shutdown: &AtomicBool,
) -> Result<(), String> {
    let cancelled =
        || cancel.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) || super::monitor::stop_requested();
    if cancelled() {
        return Err("Voice cancelled".into());
    }
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut r = Recorder::open()?;
    recording.store(true, Ordering::Release);
    loop {
        if cancelled() {
            return Err("Voice cancelled".into());
        }
        if r.started.elapsed() >= MAX_TALK {
            return Err(
                "Recording limit reached; say it in shorter parts. The voice request was not submitted.".into(),
            );
        }
        // A fully depleted device queue can lose audio without telling the
        // client. Fail closed rather than submit a possibly truncated prompt.
        if r.finishing.is_none() && r.pending.iter().all(|&i| r.buffers[i].done()) {
            return Err("Microphone buffers overran; try a shorter request or type it instead. The voice request was not submitted.".into());
        }
        if stop.load(Ordering::Acquire) {
            r.finish()?;
            recording.store(false, Ordering::Release);
        }
        let Some(pcm) = r.poll()? else { return Ok(()) };
        if cancelled() {
            return Err("Voice cancelled".into());
        }
        if pcm.is_empty() {
            continue;
        }
        match tx.try_send(pcm) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                return Err(
                    "The session could not keep up with microphone audio. The voice request was not submitted.".into(),
                );
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return Err("Voice cancelled".into()),
        }
    }
}

impl Producer {
    fn start(stop: Arc<AtomicBool>, cancel: Arc<AtomicBool>) -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel(CHANNEL_CHUNKS);
        let recording = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let active = Arc::clone(&recording);
        let close = Arc::clone(&shutdown);
        let failure = Arc::clone(&error);
        let thread = thread::Builder::new()
            .name("freefall-microphone".into())
            .spawn(move || {
                // Hold the sender until the outcome is visible, so Disconnected
                // cannot be interpreted as a successful end before an error.
                let outcome = record(tx.clone(), &active, &stop, &cancel, &close);
                if let Err(e) = outcome {
                    *failure.lock().unwrap() = Some(e);
                }
                active.store(false, Ordering::Release);
                drop(tx);
            })
            .map_err(|e| format!("Cannot start microphone worker: {e}"))?;
        Ok(Self {
            rx,
            recording,
            shutdown,
            error,
            thread: Some(thread),
        })
    }

    fn failure(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

impl MicCapture {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_recording(&self) -> bool {
        self.producer
            .as_ref()
            .is_some_and(|p| p.recording.load(Ordering::Acquire))
    }

    /// Some(empty) is an idle poll, None is an intentional end. Cancelling
    /// discards all remaining audio and terminates the session without
    /// sending audio.end (which would otherwise submit the recording).
    pub fn next_chunk(&mut self, stop: &Arc<AtomicBool>, cancel: &Arc<AtomicBool>) -> Result<Option<Vec<u8>>, String> {
        if cancel.load(Ordering::Acquire) || super::monitor::stop_requested() {
            self.producer.take();
            self.ended = true;
            return Err("Voice cancelled".into());
        }
        if self.ended {
            return Ok(None);
        }
        if self.producer.is_none() {
            if stop.load(Ordering::Acquire) {
                self.ended = true;
                return Ok(None);
            }
            self.producer = Some(Producer::start(Arc::clone(stop), Arc::clone(cancel))?);
        }
        let p = self.producer.as_ref().unwrap();
        let result = p.rx.recv_timeout(Duration::from_millis(10));
        if cancel.load(Ordering::Acquire) || super::monitor::stop_requested() {
            self.producer.take();
            self.ended = true;
            return Err("Voice cancelled".into());
        }
        if let Some(e) = p.failure() {
            self.producer.take();
            self.ended = true;
            return Err(e);
        }
        match result {
            Ok(pcm) => Ok(Some(pcm)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(Some(Vec::new())),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.producer.take();
                self.ended = true;
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_matches_winmm_abi() {
        assert_eq!(size_of::<WaveFormat>(), 18);
        assert_eq!(HEADER_SIZE as usize, if size_of::<usize>() == 8 { 48 } else { 32 });
        assert_eq!(CHUNK_BYTES, (SAMPLE_RATE * 2 / 20) as usize);
    }

    #[test]
    fn stop_or_cancel_before_start_does_not_open_mic() {
        let yes = Arc::new(AtomicBool::new(true));
        let no = Arc::new(AtomicBool::new(false));
        let mut capture = MicCapture::new();
        assert!(!capture.is_recording());
        assert_eq!(capture.next_chunk(&yes, &no).unwrap(), None);
        assert_eq!(capture.next_chunk(&no, &no).unwrap(), None);
        let mut c = MicCapture::new();
        assert!(c.next_chunk(&no, &yes).is_err());
        assert!(!c.is_recording());
    }
}
