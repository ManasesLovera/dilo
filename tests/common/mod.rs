//! Synthetic speech and a fake microphone, shared by the tests and `examples/speech.rs`.
#![allow(dead_code)]

use std::{
    io,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, atomic::AtomicBool, mpsc},
    time::{Duration, Instant},
};

use dilo::{
    audio::{Device, FRAME_SAMPLES, FRAME_TIME, Reader, Source, Switcher, Writer},
    command::Lang,
    stt::{SAMPLE_RATE, vosk::model_dir},
};

/// Why speech tests cannot run here, if so.
pub fn missing() -> Option<String> {
    for lang in [Lang::Es, Lang::En] {
        match model_dir(lang) {
            Some(dir) if dir.is_dir() => {}
            _ => return Some(format!("the {lang:?} Vosk model is not installed")),
        }
    }
    [("espeak-ng", "--version"), ("ffmpeg", "-version")]
        .into_iter()
        .find(|(tool, flag)| Command::new(tool).arg(flag).output().is_err())
        .map(|(tool, _)| format!("{tool} is not installed"))
}

/// Speaks `text` with espeak-ng. Its default speed is 175.
pub fn synth(text: &str, lang: Lang, speed: u32) -> io::Result<Vec<i16>> {
    let voice = match lang {
        Lang::Es => "es-419",
        Lang::En => "en-us",
    };
    let speed = speed.to_string();
    let mut espeak = Command::new("espeak-ng")
        .args(["-v", voice, "-s", &speed, "--stdout", text])
        .stdout(Stdio::piped())
        .spawn()?;
    let wav = espeak.stdout.take().map_or(Stdio::null(), Stdio::from);
    let samples = decode("-".as_ref(), wav);
    espeak.wait()?;
    samples
}

/// Reads any audio file as 16 kHz mono.
pub fn load(path: &Path) -> io::Result<Vec<i16>> {
    decode(path, Stdio::null())
}

fn decode(input: &Path, stdin: Stdio) -> io::Result<Vec<i16>> {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(input)
        .args([
            "-ac",
            "1",
            "-ar",
            &SAMPLE_RATE.to_string(),
            "-f",
            "s16le",
            "-",
        ])
        .stdin(stdin)
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err(io::Error::other("ffmpeg could not read the audio"));
    }
    let (samples, _) = output.stdout.as_chunks();
    Ok(samples.iter().map(|&b| i16::from_le_bytes(b)).collect())
}

/// Samples until the last one that is louder than 1% of the peak.
pub fn voiced_len(samples: &[i16]) -> usize {
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    samples
        .iter()
        .rposition(|s| s.unsigned_abs() > peak / 100)
        .map_or(0, |last| last + 1)
}

/// Quiet room noise, about -70 dB.
pub fn room(samples: usize) -> Vec<i16> {
    let mut seed = 1u32;
    let noise = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) as i16 % 18
    };
    std::iter::repeat_with(noise).take(samples).collect()
}

/// A device that sends whatever is written to it.
struct Fake(mpsc::Sender<Writer>);

impl Source for Fake {
    type Stream = ();

    fn device(&mut self, _: Option<&str>) -> Option<Device> {
        Some(Device {
            id: "fake".into(),
            name: "Fake".into(),
        })
    }

    fn open(&mut self, _: &Device, writer: Writer, _: Arc<AtomicBool>) -> Result<(), String> {
        self.0.send(writer).map_err(|error| error.to_string())
    }
}

/// A connected queue of `frames`.
pub fn queue(frames: usize) -> (Writer, Reader) {
    let (sender, receiver) = mpsc::channel();
    let (mut switcher, reader) = Switcher::new(Fake(sender), None, frames);
    switcher.check();
    (receiver.recv().unwrap(), reader)
}

/// Writes audio at the speed of a microphone and returns when it started.
pub fn replay(writer: &mut Writer, samples: &[i16]) -> Instant {
    let start = Instant::now();
    let mut due = Duration::ZERO;
    for chunk in samples.chunks(FRAME_SAMPLES) {
        due += FRAME_TIME;
        std::thread::sleep((start + due).saturating_duration_since(Instant::now()));
        writer.write(chunk);
    }
    start
}
