//! The speech engine interface.

pub mod openrouter;
pub mod vosk;

use std::{error::Error, fmt, future::Future, pin::Pin, time::Duration};

use crate::messages::Spoken;

/// Sample rate of all audio passed between threads: 16 kHz, mono, `i16`.
pub const SAMPLE_RATE: u32 = 16_000;

/// The result of one transcription.
#[derive(Clone, Debug)]
pub struct Transcript {
    pub text: Spoken,
    /// From 0 to 1, when the engine reports it.
    pub confidence: Option<f32>,
    pub engine: &'static str,
    /// Time the engine took.
    pub elapsed: Duration,
}

/// Why a transcription failed. Messages must never contain audio, text or the API key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SttError(pub String);

impl fmt::Display for SttError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for SttError {}

/// The future returned by [`SpeechEngine::transcribe`].
pub type Transcription<'a> =
    Pin<Box<dyn Future<Output = Result<Transcript, SttError>> + Send + 'a>>;

/// Turns a whole utterance into text, so commands and dictation can change engine
/// separately.
pub trait SpeechEngine: Send {
    fn name(&self) -> &'static str;

    /// Transcribes 16 kHz mono audio (see [`SAMPLE_RATE`]).
    ///
    /// Network engines must be abortable by dropping the future. Local engines may do
    /// their CPU work when polled, so poll them only on the STT thread.
    fn transcribe<'a>(&'a mut self, audio: &'a [i16]) -> Transcription<'a>;
}
