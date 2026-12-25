use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use dilo::audio::{Device, FRAME_SAMPLES, FRAME_TIME, Reader, Source, Status, Switcher, Writer};

mod common;

const NOW: Duration = Duration::ZERO;

/// The sound system seen by the fake source.
#[derive(Default)]
struct World {
    /// Connected devices; the first is the system default.
    devices: Vec<&'static str>,
    broken: bool,
    /// The writer and failure flag of every stream opened.
    streams: Vec<(Writer, Arc<AtomicBool>)>,
    closed: usize,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<World>>);

struct Stream(Fake);

impl Drop for Stream {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().closed += 1;
    }
}

fn device(id: &str) -> Device {
    Device {
        id: id.into(),
        name: id.to_uppercase(),
    }
}

impl Source for Fake {
    type Stream = Stream;

    fn device(&mut self, pinned: Option<&str>) -> Option<Device> {
        let world = self.0.lock().unwrap();
        let mut devices = world.devices.iter();
        devices
            .find(|id| pinned.is_none_or(|pinned| **id == pinned))
            .map(|id| device(id))
    }

    fn open(
        &mut self,
        _: &Device,
        writer: Writer,
        failed: Arc<AtomicBool>,
    ) -> Result<Stream, String> {
        let mut world = self.0.lock().unwrap();
        if world.broken {
            return Err("busy".into());
        }
        world.streams.push((writer, failed));
        Ok(Stream(self.clone()))
    }
}

impl Fake {
    fn connect(&self, devices: &[&'static str]) {
        self.0.lock().unwrap().devices = devices.to_vec();
    }

    /// Sends one frame full of `value` through the stream opened at `index`.
    fn send(&self, index: usize, value: i16) {
        let mut world = self.0.lock().unwrap();
        world.streams[index].0.write(&[value; FRAME_SAMPLES]);
    }

    fn opened(&self) -> usize {
        self.0.lock().unwrap().streams.len()
    }
}

fn values(reader: &mut Reader) -> Vec<(u64, i16)> {
    std::iter::from_fn(|| reader.recv(NOW))
        .map(|frame| (frame.stream, frame.samples[0]))
        .collect()
}

#[test]
fn a_full_queue_drops_and_counts_frames_without_blocking() {
    let (mut writer, mut reader) = common::queue(3);
    let start = Instant::now();
    for value in 0..10 {
        writer.write(&[value; FRAME_SAMPLES]);
    }
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(reader.dropped(), 7);
    // The oldest frames are kept, whole and in order.
    assert_eq!(values(&mut reader), [(1, 0), (1, 1), (1, 2)]);
    // Capture goes on once there is room.
    writer.write(&[42; FRAME_SAMPLES]);
    assert_eq!(values(&mut reader), [(1, 42)]);
    assert_eq!(reader.dropped(), 7);
}

#[test]
fn callbacks_of_any_size_become_20_ms_frames() {
    let (mut writer, mut reader) = common::queue(10);
    // Frames cannot end before the queue exists.
    thread::sleep(FRAME_TIME * 4);
    let samples: Vec<i16> = (0..FRAME_SAMPLES as i16 * 4).collect();
    writer.write(&samples[..100]);
    assert!(reader.recv(NOW).is_none());
    writer.write(&samples[100..350]);
    writer.write(&samples[350..]);
    let frames: Vec<_> = std::iter::from_fn(|| reader.recv(NOW)).collect();
    let heard: Vec<i16> = frames.iter().flat_map(|frame| frame.samples).collect();
    assert_eq!(heard, samples);
    // Frames from one callback did not all end when it was called.
    assert_eq!(frames[3].end - frames[2].end, FRAME_TIME);
}

#[test]
fn the_reader_wakes_up_when_a_frame_arrives() {
    let (mut writer, mut reader) = common::queue(10);
    let thread = thread::spawn(move || {
        let start = Instant::now();
        let frame = reader.recv(Duration::from_secs(30));
        (frame.is_some(), start.elapsed())
    });
    thread::sleep(Duration::from_millis(50));
    writer.write(&[1; FRAME_SAMPLES]);
    let (received, waited) = thread.join().unwrap();
    assert!(received);
    assert!(waited < Duration::from_secs(10), "{waited:?}");
}

fn wav_bytes(samples: &[i16], channels: u16, rate: u32, bits: u16) -> Vec<u8> {
    let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut out = Vec::new();
    out.extend(b"RIFF");
    out.extend((36 + data.len() as u32).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(channels.to_le_bytes());
    out.extend(rate.to_le_bytes());
    out.extend((rate * u32::from(channels) * u32::from(bits) / 8).to_le_bytes());
    out.extend((channels * bits / 8).to_le_bytes());
    out.extend(bits.to_le_bytes());
    out.extend(b"data");
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    out
}

#[test]
fn a_wav_file_can_be_read_for_the_fake_source() {
    let dir = std::env::temp_dir().join(format!("dilo-wav-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let good = dir.join("good.wav");
    let samples = [0i16, 1, -1, 32767, -32768];
    std::fs::write(&good, wav_bytes(&samples, 1, 16000, 16)).unwrap();
    assert_eq!(dilo::audio::read_wav(&good), Ok(samples.to_vec()));
    let stereo = dir.join("stereo.wav");
    std::fs::write(&stereo, wav_bytes(&samples, 2, 16000, 16)).unwrap();
    assert!(dilo::audio::read_wav(&stereo).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_fake_source_waits_for_start_and_replays_at_microphone_speed() {
    let start = Arc::new(AtomicBool::new(false));
    let samples: Vec<i16> = (0..FRAME_SAMPLES as i16 * 3).collect();
    let (_capture, mut reader) =
        dilo::audio::Capture::start_fake(samples.clone(), start.clone()).unwrap();
    // Nothing is replayed until the listener is ready.
    assert!(reader.recv(Duration::from_millis(80)).is_none());
    let began = Instant::now();
    start.store(true, Ordering::Release);
    let mut heard = Vec::new();
    while heard.len() < samples.len() {
        let frame = reader.recv(Duration::from_secs(2)).expect("frame");
        heard.extend_from_slice(&frame.samples);
    }
    assert_eq!(heard, samples);
    assert!(began.elapsed() >= FRAME_TIME * 2, "replayed too fast");
}

#[test]
fn capture_survives_a_device_that_disappears_and_returns() {
    let fake = Fake::default();
    let (mut switcher, mut reader) = Switcher::new(fake.clone(), None, 10);
    switcher.check();
    assert_eq!(reader.status(), Status::Waiting);

    fake.connect(&["headset", "internal"]);
    switcher.check();
    switcher.check();
    assert_eq!(fake.opened(), 1, "a working stream stays open");
    assert_eq!(reader.status(), Status::Capturing(device("headset")));
    fake.send(0, 1);

    // Unplugged: the system default becomes the internal microphone.
    fake.connect(&["internal"]);
    switcher.check();
    assert_eq!(reader.status(), Status::Capturing(device("internal")));
    fake.send(0, 2);
    fake.send(1, 3);
    // The late callback of the old stream was ignored.
    assert_eq!(values(&mut reader), [(1, 1), (2, 3)]);

    fake.connect(&[]);
    switcher.check();
    assert_eq!(reader.status(), Status::Waiting);
    assert!(reader.recv(Duration::from_millis(10)).is_none());
    assert_eq!(fake.0.lock().unwrap().closed, 2);

    fake.connect(&["headset"]);
    switcher.check();
    fake.send(2, 4);
    assert_eq!(values(&mut reader), [(3, 4)]);
}

#[test]
fn a_stream_that_fails_is_opened_again() {
    let fake = Fake::default();
    fake.connect(&["internal"]);
    let (mut switcher, mut reader) = Switcher::new(fake.clone(), None, 10);
    switcher.check();
    fake.0.lock().unwrap().streams[0]
        .1
        .store(true, Ordering::Relaxed);
    fake.0.lock().unwrap().broken = true;
    switcher.check();
    let failed = Status::Failed(device("internal"), "busy".into());
    assert_eq!(reader.status(), failed);
    fake.0.lock().unwrap().broken = false;
    switcher.check();
    assert_eq!(reader.status(), Status::Capturing(device("internal")));
    fake.send(1, 5);
    assert_eq!(values(&mut reader).len(), 1);
}

#[test]
fn a_pinned_device_is_never_replaced() {
    let fake = Fake::default();
    fake.connect(&["internal"]);
    let (mut switcher, reader) = Switcher::new(fake.clone(), Some("headset".into()), 10);
    switcher.check();
    assert_eq!(reader.status(), Status::Waiting);
    fake.connect(&["internal", "headset"]);
    switcher.check();
    assert_eq!(reader.status(), Status::Capturing(device("headset")));
    fake.connect(&["internal"]);
    switcher.check();
    assert_eq!(reader.status(), Status::Waiting);
    assert_eq!(fake.opened(), 1);
}
