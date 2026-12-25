//! Silence detection.
//!
//! A frame has voice when earshot thinks so and it is clearly louder than the noise of
//! the current microphone. The noise level is learned from frames without voice and
//! remembered for each device.

use std::collections::HashMap;

use earshot::{Detector, FRAME_SIZE};

use crate::audio::Samples;

/// Noise level assumed for a new microphone, in dB relative to full scale. It is low so
/// speech is heard at once; real noise raises it within a second.
const QUIET: f32 = -70.0;
/// The highest noise level learned, so loud sounds cannot make Dilo deaf.
const LOUDEST_NOISE: f32 = -35.0;
/// How much louder than the noise a voice must be, in dB.
const MARGIN: f32 = 8.0;
/// Share of the difference applied per frame when the noise rises or falls.
const RISE: f32 = 0.05;
const FALL: f32 = 0.2;

pub struct Vad {
    detector: Box<Detector>,
    /// earshot takes 256 samples at a time, less than a frame.
    pending: Vec<i16>,
    noise: f32,
    device: String,
    /// Noise levels of the other devices.
    known: HashMap<String, f32>,
}

impl Default for Vad {
    fn default() -> Self {
        Self {
            detector: Detector::default_boxed(),
            pending: Vec::with_capacity(FRAME_SIZE * 3),
            noise: QUIET,
            device: String::new(),
            known: HashMap::new(),
        }
    }
}

impl Vad {
    /// Starts a new stream from `device`, with the noise level it had before.
    pub fn switch(&mut self, device: &str) {
        self.detector.reset();
        self.pending.clear();
        if self.device != device {
            let old = std::mem::replace(&mut self.device, device.to_owned());
            self.known.insert(old, self.noise);
            self.noise = self.known.remove(device).unwrap_or(QUIET);
        }
    }

    /// Whether the frame has voice.
    pub fn is_voice(&mut self, frame: &Samples) -> bool {
        self.pending.extend_from_slice(frame);
        let mut voice = false;
        while self.pending.len() >= FRAME_SIZE {
            let score = self.detector.predict(&self.pending[..FRAME_SIZE]);
            voice |= score.is_voice();
            self.pending.drain(..FRAME_SIZE);
        }
        let level = level(frame);
        if !voice {
            let speed = if level > self.noise { RISE } else { FALL };
            self.noise += (level.clamp(QUIET, LOUDEST_NOISE) - self.noise) * speed;
        }
        voice && level > self.noise + MARGIN
    }

    /// The learned noise level, in dB relative to full scale.
    pub fn noise(&self) -> f32 {
        self.noise
    }
}

/// Average level in dB relative to full scale.
fn level(frame: &Samples) -> f32 {
    let sum: f32 = frame.iter().map(|&s| f32::from(s) * f32::from(s)).sum();
    let mean = sum / frame.len() as f32 / (32768.0 * 32768.0);
    10.0 * mean.max(1e-10).log10()
}
