//! Microphone capture, device switching and the bounded frame queue.
//!
//! The audio callback owns a [`Writer`], which cuts samples into 20 ms frames and copies
//! them into preallocated slots. It never locks, allocates or logs: when the queue is
//! full the frame is dropped and counted. The STT thread owns the [`Reader`].
//!
//! Another thread checks twice per second which device should be used. It reopens the
//! stream when the system default input changes, or when the device fails, disappears or
//! comes back.

use std::{
    env,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicI16, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle, Thread},
    time::{Duration, Instant},
};

use cpal::{
    BufferSize, ErrorKind, HostId, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

use crate::stt::SAMPLE_RATE;

/// Samples in a 20 ms frame.
pub const FRAME_SAMPLES: usize = SAMPLE_RATE as usize / 50;
pub const FRAME_TIME: Duration = Duration::from_millis(20);
pub type Samples = [i16; FRAME_SAMPLES];

/// Frames the queue holds: 2 seconds.
pub const QUEUE_FRAMES: usize = 100;

const CHECK_EVERY: Duration = Duration::from_millis(500);
const OPEN_TIMEOUT: Duration = Duration::from_secs(2);

/// 20 ms of 16 kHz mono audio.
#[derive(Clone)]
pub struct Frame {
    /// Changes when capture restarts: audio before and after is not contiguous.
    pub stream: u64,
    /// When the last sample arrived. The delay of the audio system is not included.
    pub end: Instant,
    pub samples: Samples,
}

struct Slot {
    stream: AtomicU64,
    end_nanos: AtomicU64,
    samples: [AtomicI16; FRAME_SAMPLES],
}

struct Shared {
    slots: Box<[Slot]>,
    /// Frames ever written and read. Their difference is the queue length.
    written: AtomicUsize,
    read: AtomicUsize,
    dropped: AtomicU64,
    /// The stream allowed to write, 0 for none.
    active: AtomicU64,
    start: Instant,
    reader: OnceLock<Thread>,
    /// Never touched by the audio callback.
    status: Mutex<Status>,
}

impl Shared {
    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The input side of the queue, for one stream.
pub struct Writer {
    shared: Arc<Shared>,
    stream: u64,
    partial: Samples,
    filled: usize,
}

impl Writer {
    /// Queues 16 kHz mono samples. Safe to call from a real-time audio callback.
    pub fn write(&mut self, mut samples: &[i16]) {
        // A replaced stream may still deliver its last callback. If the switch happens
        // during this call, the worst case is one mixed frame at the start of a stream.
        if self.shared.active.load(Ordering::Acquire) != self.stream {
            return;
        }
        let now = Instant::now();
        while !samples.is_empty() {
            let count = samples.len().min(FRAME_SAMPLES - self.filled);
            let (head, rest) = samples.split_at(count);
            self.partial[self.filled..self.filled + count].copy_from_slice(head);
            self.filled += count;
            samples = rest;
            if self.filled == FRAME_SAMPLES {
                self.filled = 0;
                let later = Duration::from_secs(rest.len() as u64) / SAMPLE_RATE;
                self.push(now.checked_sub(later).unwrap_or(now));
            }
        }
    }

    fn push(&self, end: Instant) {
        let shared = &*self.shared;
        let written = shared.written.load(Ordering::Relaxed);
        if written.wrapping_sub(shared.read.load(Ordering::Acquire)) >= shared.slots.len() {
            shared.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let slot = &shared.slots[written % shared.slots.len()];
        let nanos = end.saturating_duration_since(shared.start).as_nanos() as u64;
        slot.stream.store(self.stream, Ordering::Relaxed);
        slot.end_nanos.store(nanos, Ordering::Relaxed);
        for (to, from) in slot.samples.iter().zip(&self.partial) {
            to.store(*from, Ordering::Relaxed);
        }
        shared
            .written
            .store(written.wrapping_add(1), Ordering::Release);
        if let Some(reader) = shared.reader.get() {
            reader.unpark();
        }
    }
}

/// The output side of the queue. Use it from a single thread.
pub struct Reader(Arc<Shared>);

impl Reader {
    /// The next frame, or `None` if none arrives in time.
    pub fn recv(&mut self, timeout: Duration) -> Option<Frame> {
        self.0.reader.get_or_init(thread::current);
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(frame) = self.pop() {
                return Some(frame);
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            thread::park_timeout(left);
        }
    }

    fn pop(&mut self) -> Option<Frame> {
        let shared = &*self.0;
        let read = shared.read.load(Ordering::Relaxed);
        if read == shared.written.load(Ordering::Acquire) {
            return None;
        }
        let slot = &shared.slots[read % shared.slots.len()];
        let mut samples = [0; FRAME_SAMPLES];
        for (to, from) in samples.iter_mut().zip(&slot.samples) {
            *to = from.load(Ordering::Relaxed);
        }
        let end = Duration::from_nanos(slot.end_nanos.load(Ordering::Relaxed));
        let frame = Frame {
            stream: slot.stream.load(Ordering::Relaxed),
            end: shared.start + end,
            samples,
        };
        shared.read.store(read.wrapping_add(1), Ordering::Release);
        Some(frame)
    }

    /// Frames lost because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.0.dropped.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> Status {
        self.0.status().clone()
    }
}

/// A capture device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Stable across reconnections.
    pub id: String,
    /// For people, such as "Built-in Audio Analog Stereo".
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// No usable device; capture starts when one appears.
    Waiting,
    Capturing(Device),
    /// The device could not be opened; it is tried again.
    Failed(Device, String),
}

/// Where audio comes from: microphones, or a fake in tests.
pub trait Source {
    /// Capture stops when it is dropped.
    type Stream;

    /// The device to use now: the pinned one, or the system default input.
    fn device(&mut self, pinned: Option<&str>) -> Option<Device>;

    /// Starts sending audio to `writer`. Sets `failed` if the stream stops by itself.
    fn open(
        &mut self,
        device: &Device,
        writer: Writer,
        failed: Arc<AtomicBool>,
    ) -> Result<Self::Stream, String>;
}

struct Current<S> {
    device: Device,
    failed: Arc<AtomicBool>,
    _stream: S,
}

/// Keeps the right device open.
pub struct Switcher<S: Source> {
    source: S,
    pinned: Option<String>,
    shared: Arc<Shared>,
    current: Option<Current<S::Stream>>,
    streams: u64,
}

impl<S: Source> Switcher<S> {
    /// `pinned` is a device ID or part of its name; `None` follows the system default.
    /// While a pinned device is missing, no other one is used.
    pub fn new(source: S, pinned: Option<String>, frames: usize) -> (Self, Reader) {
        let slot = || Slot {
            stream: AtomicU64::new(0),
            end_nanos: AtomicU64::new(0),
            samples: [const { AtomicI16::new(0) }; FRAME_SAMPLES],
        };
        let shared = Arc::new(Shared {
            slots: (0..frames.max(1)).map(|_| slot()).collect(),
            written: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
            active: AtomicU64::new(0),
            start: Instant::now(),
            reader: OnceLock::new(),
            status: Mutex::new(Status::Waiting),
        });
        let switcher = Self {
            source,
            pinned,
            shared: shared.clone(),
            current: None,
            streams: 0,
        };
        (switcher, Reader(shared))
    }

    /// Opens, replaces or closes the stream if needed. Call it periodically.
    pub fn check(&mut self) {
        let wanted = self.source.device(self.pinned.as_deref());
        if let Some(current) = &self.current
            && !current.failed.load(Ordering::Relaxed)
            && wanted.as_ref() == Some(&current.device)
        {
            return;
        }
        self.shared.active.store(0, Ordering::Release);
        self.current = None;
        let Some(device) = wanted else {
            *self.shared.status() = Status::Waiting;
            return;
        };
        // Set first, because audio may arrive before `open` returns.
        *self.shared.status() = Status::Capturing(device.clone());
        self.streams += 1;
        self.shared.active.store(self.streams, Ordering::Release);
        let writer = Writer {
            shared: self.shared.clone(),
            stream: self.streams,
            partial: [0; FRAME_SAMPLES],
            filled: 0,
        };
        let failed = Arc::new(AtomicBool::new(false));
        match self.source.open(&device, writer, failed.clone()) {
            Ok(stream) => {
                self.current = Some(Current {
                    device,
                    failed,
                    _stream: stream,
                });
            }
            Err(problem) => {
                self.shared.active.store(0, Ordering::Release);
                *self.shared.status() = Status::Failed(device, problem);
            }
        }
    }
}

/// Reads a 16 kHz mono 16-bit PCM WAV file for the fake test source.
pub fn read_wav(path: &Path) -> Result<Vec<i16>, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut format = None;
    let mut data = None;
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or([0; 4])) as usize;
        let start = at + 8;
        let end = start.saturating_add(size).min(bytes.len());
        if id == b"fmt " && end - start >= 16 {
            let body = &bytes[start..end];
            format = Some((
                u16::from_le_bytes([body[0], body[1]]),
                u16::from_le_bytes([body[2], body[3]]),
                u32::from_le_bytes([body[4], body[5], body[6], body[7]]),
                u16::from_le_bytes([body[14], body[15]]),
            ));
        } else if id == b"data" {
            data = Some(&bytes[start..end]);
        }
        at = start + size + (size & 1);
    }
    let (audio_format, channels, rate, bits) = format.ok_or("WAV has no fmt chunk")?;
    if audio_format != 1 || channels != 1 || rate != SAMPLE_RATE || bits != 16 {
        return Err(format!(
            "expected PCM 16-bit mono {SAMPLE_RATE} Hz, got format {audio_format}, {channels} channels, {rate} Hz, {bits} bits"
        ));
    }
    let data = data.ok_or("WAV has no data chunk")?;
    Ok(data
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect())
}

/// Sends the samples of a WAV file to the queue at microphone speed, after `start`.
struct ReplaySource {
    samples: Arc<Vec<i16>>,
    start: Arc<AtomicBool>,
    /// Test hook: device appears only after this delay, to exercise waiting.
    ready_after: Option<Duration>,
    created: Instant,
}

struct ReplayStream {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for ReplayStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Source for ReplaySource {
    type Stream = ReplayStream;

    fn device(&mut self, _: Option<&str>) -> Option<Device> {
        if let Some(delay) = self.ready_after
            && self.created.elapsed() < delay
        {
            return None;
        }
        Some(Device {
            id: "fake-wav".into(),
            name: "Synthetic WAV".into(),
        })
    }

    fn open(
        &mut self,
        _: &Device,
        mut writer: Writer,
        _: Arc<AtomicBool>,
    ) -> Result<Self::Stream, String> {
        let samples = self.samples.clone();
        let start = self.start.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let handle = thread::Builder::new()
            .name("audio-wav".into())
            .spawn(move || {
                while !start.load(Ordering::Acquire) {
                    if stopped.load(Ordering::Acquire) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                let began = Instant::now();
                let mut due = Duration::ZERO;
                for chunk in samples.chunks(FRAME_SAMPLES) {
                    if stopped.load(Ordering::Acquire) {
                        return;
                    }
                    due += FRAME_TIME;
                    let wait = (began + due).saturating_duration_since(Instant::now());
                    if !wait.is_zero() {
                        thread::sleep(wait);
                    }
                    writer.write(chunk);
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(ReplayStream {
            stop,
            handle: Some(handle),
        })
    }
}

/// Microphone capture on its own thread. Dropping it stops the capture.
pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// Replays a WAV file at microphone speed after `start` becomes true. For tests
    /// through the `DILO_FAKE_WAV` environment variable; no microphone is opened.
    pub fn start_fake(
        samples: Vec<i16>,
        start: Arc<AtomicBool>,
    ) -> std::io::Result<(Self, Reader)> {
        let source = ReplaySource {
            samples: Arc::new(samples),
            start,
            ready_after: env::var("DILO_FAKE_WAV_WAIT_MS")
                .ok()
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_millis),
            created: Instant::now(),
        };
        // A generous queue keeps synthetic replay intact when the test machine is
        // loaded and the STT thread briefly falls behind real time.
        let (mut switcher, reader) = Switcher::new(source, None, QUEUE_FRAMES * 30);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::Builder::new().name("audio".into()).spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                switcher.check();
                thread::park_timeout(CHECK_EVERY);
            }
        })?;
        Ok((
            Self {
                stop,
                thread: Some(thread),
            },
            reader,
        ))
    }

    /// See [`Switcher::new`] for `pinned`.
    pub fn start(pinned: Option<String>) -> std::io::Result<(Self, Reader)> {
        let (mut switcher, reader) = Switcher::new(Microphones::default(), pinned, QUEUE_FRAMES);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::Builder::new().name("audio".into()).spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                switcher.check();
                thread::park_timeout(CHECK_EVERY);
            }
        })?;
        let capture = Self {
            stop,
            thread: Some(thread),
        };
        Ok((capture, reader))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            // It only fails if the thread panicked, and then capture has stopped too.
            let _ = thread.join();
        }
    }
}

/// Microphones through the PulseAudio protocol, which PipeWire also serves. Unlike ALSA
/// it names the default input, and the server converts to 16 kHz mono.
#[derive(Default)]
struct Microphones {
    host: Option<cpal::Host>,
}

impl Microphones {
    fn find(&mut self, wanted: impl Fn(&Device) -> bool) -> Option<(Device, cpal::Device)> {
        let Ok(devices) = self.host()?.input_devices() else {
            // The connection is lost, for example because the server restarted.
            self.host = None;
            return None;
        };
        devices
            .filter_map(|device| Some((describe(&device)?, device)))
            .find(|(device, _)| wanted(device))
    }

    fn host(&mut self) -> Option<&cpal::Host> {
        if self.host.is_none() {
            self.host = cpal::host_from_id(HostId::PulseAudio).ok();
        }
        self.host.as_ref()
    }
}

/// `None` for sound output monitors, so Dilo never listens to the computer itself.
fn describe(device: &cpal::Device) -> Option<Device> {
    let id = device.id().ok()?.id().to_owned();
    (!id.ends_with(".monitor")).then(|| Device {
        id,
        name: device.to_string(),
    })
}

impl Source for Microphones {
    type Stream = cpal::Stream;

    fn device(&mut self, pinned: Option<&str>) -> Option<Device> {
        if let Some(pinned) = pinned {
            let part = pinned.to_lowercase();
            return self
                .find(|device| device.id == pinned || device.name.to_lowercase().contains(&part))
                .map(|(device, _)| device);
        }
        if let Some(device) = self.host()?.default_input_device() {
            return describe(&device);
        }
        // There is no input or the connection is lost: listing the devices tells which.
        self.find(|_| false);
        None
    }

    fn open(
        &mut self,
        device: &Device,
        mut writer: Writer,
        failed: Arc<AtomicBool>,
    ) -> Result<Self::Stream, String> {
        let (_, input) = self
            .find(|found| found.id == device.id)
            .ok_or("the device disappeared")?;
        let config = StreamConfig {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            buffer_size: BufferSize::Fixed(FRAME_SAMPLES as u32),
        };
        let stream = input
            .build_input_stream(
                config,
                move |samples: &[i16], _| writer.write(samples),
                move |error| {
                    let running = matches!(
                        error.kind(),
                        ErrorKind::DeviceChanged | ErrorKind::Xrun | ErrorKind::RealtimeDenied
                    );
                    if !running {
                        failed.store(true, Ordering::Relaxed);
                    }
                },
                Some(OPEN_TIMEOUT),
            )
            .map_err(|error| error.to_string())?;
        stream.play().map_err(|error| error.to_string())?;
        Ok(stream)
    }
}
