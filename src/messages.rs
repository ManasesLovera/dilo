//! Typed messages between the core and the X11, STT and IO threads.
//!
//! Every thread sends [`Event`]s into the core's single queue. The core answers each
//! one with [`Action`]s, which the event loop routes in order to the thread named by
//! the variant. The loop owns the channels, and sending must never block the core.
//! Audio queues are bounded and drop frames when full.
//!
//! Cancellation: work carries the [generation](crate::core::Generation) it belongs
//! to. Threads hold a clone of the counter and check it before every click, key or
//! typed batch, and before using a result.

use std::{fmt, time::Instant};

use crate::{
    command::{Key, Recognition, Scroll, Tab},
    core::State,
    labels::{Label, Rect},
    metrics::CommandId,
};

/// Text the user said, typed or dictated. `Debug` hides it so it cannot reach a log.
#[derive(Clone, PartialEq, Eq)]
pub struct Spoken(pub String);

impl fmt::Debug for Spoken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Spoken(<redacted>)")
    }
}

/// 16 kHz mono samples. `Debug` shows only how many there are.
#[derive(Clone, PartialEq, Eq)]
pub struct Audio(pub Vec<i16>);

impl fmt::Debug for Audio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Audio({} samples)", self.0.len())
    }
}

/// Input to the core.
#[derive(Clone, Debug)]
pub enum Event {
    Stt(SttEvent),
    X11(X11Event),
    Io(IoEvent),
    /// Time passed; send it when [`Core::deadline`](crate::core::Core::deadline) is
    /// reached. Ask again after every event, since it moves.
    Tick,
}

/// Timestamps of one utterance, for metrics.
#[derive(Clone, Copy, Debug)]
pub struct SpeechTimes {
    pub speech_end: Instant,
    pub silence_confirmed: Instant,
    pub stt_done: Instant,
}

#[derive(Clone, Debug)]
pub enum SttEvent {
    /// The wake word, accepted only after a silence. Send it before the command when
    /// both were heard in one phrase.
    Wake,
    /// Voice started; suspends the listening timeout until [`SttEvent::SpeechEnded`].
    SpeechStarted,
    /// Voice stopped; restarts the listening timeout.
    ///
    /// Every `SpeechStarted` must be followed by one of these, after the phrase's
    /// [`SttEvent::Heard`] if there is one, or the core listens forever. That includes
    /// noise with no text, decoding errors, a lost or switched microphone, and a state
    /// change that resets the recognizer.
    SpeechEnded,
    /// A finished phrase, with what each local model heard.
    Heard {
        id: CommandId,
        /// The generation when the speech started.
        generation: u64,
        candidates: Vec<Recognition>,
        times: SpeechTimes,
    },
    /// The recorded utterance that follows [`SttRequest::StartDictation`].
    DictationAudio {
        id: CommandId,
        generation: u64,
        audio: Audio,
    },
    /// No usable audio was recorded, for example silence or a lost microphone.
    DictationFailed { generation: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SttRequest {
    /// `Idle`: listen for the wake word. `Listening`: commands. `Dictating`: keep
    /// listening locally for "para" or "stop" alone.
    SetState(State),
    /// The numbers on screen (empty when hidden), for the vocabulary. Use
    /// [`Number::may_continue_to`](crate::numbers::Number::may_continue_to) to decide
    /// whether to wait longer before ending a phrase.
    SetLabels(Vec<u32>),
    /// Record one utterance and send it as [`SttEvent::DictationAudio`].
    StartDictation { generation: u64 },
}

#[derive(Clone, Debug)]
pub enum X11Event {
    Hotkey,
    /// A line from the typed-command box.
    Typed {
        id: CommandId,
        text: Spoken,
    },
    /// The active window moved, scrolled or lost focus, so labels are wrong.
    WindowChanged,
    /// The active terminal runs herdr, so this tab action belongs to herdr.
    UseHerdr {
        id: CommandId,
        generation: u64,
        tab: Tab,
    },
    /// The X server confirmed a request. For metrics; the core ignores it.
    Done {
        id: CommandId,
        at: Instant,
    },
}

/// Input to perform in the active window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Click {
        x: i32,
        y: i32,
    },
    Press(Key),
    Scroll(Scroll),
    /// Never contains control characters, so it cannot press Enter.
    Type(Spoken),
    /// Uses the active application's key map.
    DeleteWord,
    /// Uses the active application's key map, or answers [`X11Event::UseHerdr`].
    Tab(Tab),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum X11Request {
    /// Replace any labels on screen with these.
    ShowLabels {
        id: CommandId,
        generation: u64,
        labels: Vec<Label>,
    },
    HideLabels,
    Perform {
        id: CommandId,
        generation: u64,
        input: Input,
    },
}

#[derive(Clone, Debug)]
pub enum IoEvent {
    /// Answer to [`IoRequest::Scan`] or [`IoRequest::ZoomGrid`]. `scan` is copied
    /// from the request; only the latest one is accepted.
    Scanned {
        id: CommandId,
        generation: u64,
        scan: u64,
        labels: Vec<Label>,
    },
    /// Answer to [`IoRequest::Transcribe`]; `None` if it failed.
    Transcribed {
        id: CommandId,
        generation: u64,
        text: Option<Spoken>,
    },
    /// A command from `dilo cmd`.
    Typed { id: CommandId, text: Spoken },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IoRequest {
    /// Find the labels of the active window.
    Scan {
        id: CommandId,
        generation: u64,
        scan: u64,
    },
    /// Lay out a finer grid inside `area`.
    ZoomGrid {
        id: CommandId,
        generation: u64,
        scan: u64,
        area: Rect,
        level: u8,
    },
    /// Activate an element in the browser.
    Activate {
        id: CommandId,
        generation: u64,
        element: u64,
    },
    /// Start an application: program followed by its arguments, without a shell.
    Open {
        id: CommandId,
        generation: u64,
        argv: Vec<String>,
    },
    HerdrTab {
        id: CommandId,
        generation: u64,
        tab: Tab,
    },
    Transcribe {
        id: CommandId,
        generation: u64,
        audio: Audio,
    },
    /// Show the state in the status icon.
    Status(State),
    /// Abort requests in flight.
    Cancel,
}

/// Why nothing ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    /// Not a whole command, too unsure, or the two languages disagree.
    NotACommand,
    /// Recognized before a cancellation.
    Stale,
    /// Heard while idle or dictating.
    NotListening,
    UnknownLabel,
    DictationFailed,
}

/// Output of the core.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    X11(X11Request),
    Stt(SttRequest),
    Io(IoRequest),
    /// For metrics: the command type, never its text.
    Parsed {
        id: CommandId,
        kind: &'static str,
    },
    /// For metrics and user feedback.
    Rejected {
        id: CommandId,
        reason: Rejection,
    },
}
