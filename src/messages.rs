//! Typed messages between the core and the desktop, STT and IO threads.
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
    labels::{Label, Rect, Surface},
    metrics::CommandId,
    widget::WidgetStatus,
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

/// Why the event loop woke up.
#[derive(Clone, Debug)]
pub enum Incoming {
    Core(Event),
    Quit,
}

/// Input to the core.
#[derive(Clone, Debug)]
pub enum Event {
    Stt(SttEvent),
    Desktop(DesktopEvent),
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
        times: SpeechTimes,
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

/// The active window as the desktop backend sees it, for scans and grid fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveWindowInfo {
    pub pid: u32,
    pub class: String,
    /// Visible window area without shadows, in the coordinates of [`Rect`].
    pub geometry: Rect,
    /// Backend-specific ID of the active toplevel, stable while the window exists.
    /// On X11 it is the window ID, or the root window when no window is active. On
    /// GNOME it is Mutter's window ID, or 0 when no window has focus.
    pub window: u64,
    /// How the application's own coordinates map to the desktop, if not one to one
    /// from the corner of `geometry`.
    pub surface: Option<Surface>,
}

/// A fixed, localized-safe message drawn by the overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// Terminals have no labels; typing and keys still work.
    Terminal,
    /// Herdr appears to run in the terminal, but Dilo cannot tell which tab safely.
    HerdrUncertain,
    /// A herdr tab command failed or timed out.
    HerdrFailed,
    /// The daily dictation spend cap is reached.
    DictationCap,
    /// Cloud dictation has no API key configured.
    DictationNoKey,
    /// Cloud dictation cannot reach the network.
    DictationNoNetwork,
    /// Cloud dictation failed (timeout, server error or no speech).
    DictationFailed,
}

impl Notice {
    pub fn text(self) -> &'static str {
        match self {
            Self::Terminal => "Terminal: no labels here; use typing and keys",
            Self::HerdrUncertain => "herdr tab: not sure which tab; nothing done",
            Self::HerdrFailed => "herdr tab: command failed",
            Self::DictationCap => "Dictation limit reached; local commands still work",
            Self::DictationNoKey => "Dictation needs OPENROUTER_API_KEY; local commands still work",
            Self::DictationNoNetwork => {
                "Dictation unavailable: no network; local commands still work"
            }
            Self::DictationFailed => "Dictation failed; local commands still work",
        }
    }

    pub fn is_dictation(self) -> bool {
        matches!(
            self,
            Self::DictationCap
                | Self::DictationNoKey
                | Self::DictationNoNetwork
                | Self::DictationFailed
        )
    }
}

#[derive(Clone, Debug)]
pub enum DesktopEvent {
    Hotkey,
    /// The floating logo's stop button: same as `para`/`stop`.
    Stop,
    /// The small typed-command box opened or was cancelled.
    TypedBox {
        open: bool,
    },
    /// The active window changed or its client area moved or resized.
    ActiveWindow(ActiveWindowInfo),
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
    /// The terminal could be herdr's, so the tab action was skipped instead.
    Notice {
        id: CommandId,
        generation: u64,
        notice: Notice,
    },
    /// The desktop confirmed a request. For metrics; the core ignores it.
    Done {
        id: CommandId,
        at: Instant,
    },
    /// Work was skipped because its generation is stale. The core ignores it.
    Cancelled {
        id: CommandId,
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
    /// Type text only if the original window still has keyboard focus.
    TypeInWindow {
        text: Spoken,
        window: Option<u64>,
    },
    /// Uses the active application's key map.
    DeleteWord,
    /// Uses the active application's key map, or answers [`DesktopEvent::UseHerdr`].
    Tab(Tab),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesktopRequest {
    /// Replace any labels on screen with these.
    ShowLabels {
        id: CommandId,
        generation: u64,
        labels: Vec<Label>,
        notice: Option<Notice>,
    },
    HideLabels,
    OpenBox {
        id: CommandId,
        generation: u64,
    },
    Perform {
        id: CommandId,
        generation: u64,
        /// The window that was active when the core decided this. A backend whose own
        /// view may already be newer must refuse input if another window has focus.
        window: Option<u64>,
        input: Input,
    },
    /// Change what the floating logo shows.
    WidgetStatus(WidgetStatus),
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
        /// The names came from the browser extension, which also draws them.
        browser: bool,
    },
    /// Answer to [`IoRequest::Transcribe`]; `None` if it failed.
    Transcribed {
        id: CommandId,
        generation: u64,
        text: Option<Spoken>,
        /// When the response first arrived and when its body was complete, for metrics.
        first_byte: Option<Instant>,
        response_done: Option<Instant>,
    },
    /// Cloud dictation could not run (cap, key, network or provider error).
    DictationUnavailable { generation: u64, notice: Notice },
    /// Answer to [`IoRequest::Activate`].
    BrowserActivated {
        id: CommandId,
        generation: u64,
        ok: bool,
    },
    /// Answer to [`IoRequest::HerdrTab`].
    HerdrDone {
        id: CommandId,
        generation: u64,
        ok: bool,
    },
    /// A command from `dilo cmd`.
    Typed { id: CommandId, text: Spoken },
    /// Open the typed-command box, requested by `dilo box`.
    OpenBox { id: CommandId },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IoRequest {
    /// Find the labels of the active window.
    Scan {
        id: CommandId,
        generation: u64,
        scan: u64,
        window: Option<ActiveWindowInfo>,
    },
    /// Lay out a finer grid inside `area`.
    ZoomGrid {
        id: CommandId,
        generation: u64,
        scan: u64,
        area: Rect,
        level: u8,
    },
    /// Hide any labels drawn by the browser extension.
    ClearBrowser,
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
    /// Warm the dictation connection when dictation is activated.
    PrepareDictation { generation: u64 },
    Transcribe {
        id: CommandId,
        generation: u64,
        audio: Audio,
    },
    /// Show the state in the status icon.
    Status(State),
    /// Answer a waiting `dilo cmd` client.
    Complete { id: CommandId, outcome: Outcome },
    /// Abort requests in flight.
    Cancel,
}

/// What a typed command ended up doing, for `dilo cmd` and metrics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Labels { count: usize },
    Grid { count: usize },
    Notice(Notice),
    Zoomed { count: usize },
    Clicked,
    Executed(&'static str),
    Stopped,
    Rejected(Rejection),
    Cancelled,
}

impl Outcome {
    /// A short line with no spoken text, printed by `dilo cmd`.
    pub fn message(&self) -> String {
        match self {
            Self::Labels { count } => format!("labels: {count}"),
            Self::Grid { count } => format!("grid: {count}"),
            Self::Notice(Notice::Terminal) => "notice: terminal".into(),
            Self::Notice(Notice::HerdrUncertain) => "notice: herdr uncertain".into(),
            Self::Notice(Notice::HerdrFailed) => "notice: herdr failed".into(),
            Self::Notice(Notice::DictationCap) => "notice: dictation cap".into(),
            Self::Notice(Notice::DictationNoKey) => "notice: dictation no key".into(),
            Self::Notice(Notice::DictationNoNetwork) => "notice: dictation no network".into(),
            Self::Notice(Notice::DictationFailed) => "notice: dictation failed".into(),
            Self::Zoomed { count } => format!("zoomed: {count}"),
            Self::Clicked => "clicked".into(),
            Self::Executed(kind) => format!("{kind}: ok"),
            Self::Stopped => "stopped".into(),
            Self::Rejected(reason) => format!("rejected: {}", reason.name()),
            Self::Cancelled => "cancelled".into(),
        }
    }

    pub fn ok(&self) -> bool {
        !matches!(self, Self::Rejected(_) | Self::Cancelled)
    }
}

/// Why nothing ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    /// Not a whole command, or too unsure.
    NotACommand,
    /// Recognized before a cancellation.
    Stale,
    /// Heard while idle or dictating.
    NotListening,
    UnknownLabel,
    DictationFailed,
    ClickFailed,
}

impl Rejection {
    pub fn name(self) -> &'static str {
        match self {
            Self::NotACommand => "not a command",
            Self::Stale => "stale",
            Self::NotListening => "not listening",
            Self::UnknownLabel => "unknown label",
            Self::DictationFailed => "dictation failed",
            Self::ClickFailed => "click failed",
        }
    }
}

/// Output of the core.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Desktop(DesktopRequest),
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
    /// Work that was waiting (for example a scan) was superseded or cancelled.
    /// Completes a waiting client only if its command is still pending.
    Cancelled {
        id: CommandId,
        reason: Rejection,
    },
    /// Work that did not go through the desktop backend finished with this outcome.
    Finished {
        id: CommandId,
        outcome: Outcome,
    },
}
