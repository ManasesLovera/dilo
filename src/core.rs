//! The state machine: states, listening timeout and cancellation.
//!
//! It does no I/O and reads no clock: every input is an [`Event`] with the current
//! time, and every effect is a returned [`Action`].

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    command::{self, Apps, Command},
    config::Config,
    labels::{Label, Target},
    messages::{
        Action, Event, Input, IoEvent, IoRequest, Rejection, Spoken, SttEvent, SttRequest,
        X11Event, X11Request,
    },
    metrics::CommandId,
};

/// The cancellation counter shared by all threads. Work from an older generation must
/// be discarded.
#[derive(Clone, Debug, Default)]
pub struct Generation(Arc<AtomicU64>);

impl Generation {
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.current() == generation
    }

    /// Makes all earlier work stale.
    pub fn cancel(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Idle,
    Listening,
    Dictating,
}

pub struct Core {
    state: State,
    generation: Generation,
    apps: Apps,
    timeout: Duration,
    min_confidence: f32,
    /// Set only while listening.
    deadline: Option<Instant>,
    labels: Vec<Label>,
    /// Number of the latest scan requested.
    scans: u64,
    scan_pending: bool,
}

impl Core {
    pub fn new(config: &Config, generation: Generation) -> Self {
        Self {
            state: State::Idle,
            generation,
            apps: config.apps.clone(),
            timeout: config.listening_timeout,
            min_confidence: config.min_confidence,
            deadline: None,
            labels: Vec::new(),
            scans: 0,
            scan_pending: false,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// When the loop must send [`Event::Tick`], if ever.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Applies one event and returns what to do, in order.
    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        // Checked on every event, so a late tick cannot extend the listening time.
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.forget_labels(&mut out);
            self.set_state(State::Idle, now, &mut out);
        }
        match event {
            Event::Tick | Event::X11(X11Event::Done { .. }) => {}
            Event::Stt(event) => self.stt(event, now, &mut out),
            Event::X11(X11Event::Hotkey) => match self.state {
                State::Idle => self.set_state(State::Listening, now, &mut out),
                State::Listening | State::Dictating => self.cancel(now, &mut out),
            },
            Event::X11(X11Event::Typed { id, text }) | Event::Io(IoEvent::Typed { id, text }) => {
                self.typed(id, &text, now, &mut out)
            }
            Event::X11(X11Event::WindowChanged) => self.forget_labels(&mut out),
            Event::X11(X11Event::UseHerdr {
                id,
                generation,
                tab,
            }) => {
                if self.generation.is_current(generation) {
                    out.push(Action::Io(IoRequest::HerdrTab {
                        id,
                        generation,
                        tab,
                    }));
                }
            }
            Event::Io(IoEvent::Scanned {
                id,
                generation,
                scan,
                labels,
            }) => {
                let wanted = self.scan_pending && scan == self.scans;
                if wanted && self.generation.is_current(generation) {
                    self.scan_pending = false;
                    self.labels = labels;
                    let numbers = self.labels.iter().map(|label| label.number).collect();
                    out.push(Action::X11(X11Request::ShowLabels {
                        id,
                        generation,
                        labels: self.labels.clone(),
                    }));
                    out.push(Action::Stt(SttRequest::SetLabels(numbers)));
                    // The user gets the whole timeout to read the labels.
                    self.set_state(self.state, now, &mut out);
                }
            }
            Event::Io(IoEvent::Transcribed {
                id,
                generation,
                text,
            }) => {
                if self.dictating(generation) {
                    self.set_state(State::Listening, now, &mut out);
                    out.push(match text.and_then(|text| command::typable(&text.0)) {
                        Some(text) => perform(id, generation, Input::Type(text)),
                        None => rejected(id, Rejection::DictationFailed),
                    });
                }
            }
        }
        out
    }

    fn stt(&mut self, event: SttEvent, now: Instant, out: &mut Vec<Action>) {
        match event {
            SttEvent::Wake => {
                if self.state != State::Dictating {
                    self.set_state(State::Listening, now, out);
                }
            }
            SttEvent::SpeechStarted => {
                if self.state == State::Listening {
                    self.set_state(State::Listening, now, out);
                }
            }
            SttEvent::Heard {
                id,
                generation,
                candidates,
                times: _,
            } => {
                let found = command::resolve(&candidates, &self.apps, self.min_confidence);
                match found {
                    None => out.push(rejected(id, Rejection::NotACommand)),
                    // Stop applies in every state, even if heard before a cancel.
                    Some((Command::Stop, _)) => {
                        out.push(parsed(id, &Command::Stop));
                        self.cancel(now, out);
                    }
                    Some(_) if !self.generation.is_current(generation) => {
                        out.push(rejected(id, Rejection::Stale));
                    }
                    Some(_) if self.state != State::Listening => {
                        out.push(rejected(id, Rejection::NotListening));
                    }
                    Some((command, _)) => self.run(id, command, now, out),
                }
            }
            SttEvent::DictationAudio {
                id,
                generation,
                audio,
            } => {
                if self.dictating(generation) {
                    out.push(Action::Io(IoRequest::Transcribe {
                        id,
                        generation,
                        audio,
                    }));
                }
            }
            SttEvent::DictationFailed { generation } => {
                if self.dictating(generation) {
                    self.set_state(State::Listening, now, out);
                }
            }
        }
    }

    /// A typed command is explicit, so it also works while idle.
    fn typed(&mut self, id: CommandId, text: &Spoken, now: Instant, out: &mut Vec<Action>) {
        match command::parse(&text.0, &self.apps) {
            None => out.push(rejected(id, Rejection::NotACommand)),
            Some(Command::Stop) => {
                out.push(parsed(id, &Command::Stop));
                self.cancel(now, out);
            }
            Some(_) if self.state == State::Dictating => {
                out.push(rejected(id, Rejection::NotListening));
            }
            Some(command) => self.run(id, command, now, out),
        }
    }

    fn run(&mut self, id: CommandId, command: Command, now: Instant, out: &mut Vec<Action>) {
        let generation = self.generation.current();
        out.push(parsed(id, &command));
        let input = match command {
            Command::Labels => {
                self.forget_labels(out);
                let scan = self.next_scan();
                out.push(Action::Io(IoRequest::Scan {
                    id,
                    generation,
                    scan,
                }));
                None
            }
            Command::Click(number) => {
                let found = self.labels.iter().find(|l| l.number == number.value);
                let Some(label) = found.copied() else {
                    out.push(rejected(id, Rejection::UnknownLabel));
                    return;
                };
                // Hidden first, so the click cannot hit the overlay's own redraw.
                self.forget_labels(out);
                match label.target {
                    Target::Point => {
                        let (x, y) = label.rect.center();
                        Some(Input::Click { x, y })
                    }
                    Target::Zoom { level } => {
                        let scan = self.next_scan();
                        out.push(Action::Io(IoRequest::ZoomGrid {
                            id,
                            generation,
                            scan,
                            area: label.rect,
                            level,
                        }));
                        None
                    }
                    Target::Browser { element } => {
                        out.push(Action::Io(IoRequest::Activate {
                            id,
                            generation,
                            element,
                        }));
                        None
                    }
                }
            }
            // Everything else changes the screen, so old labels would be wrong.
            command => {
                self.forget_labels(out);
                match command {
                    Command::Type(text) => Some(Input::Type(text)),
                    Command::Delete => Some(Input::DeleteWord),
                    Command::Press(key) => Some(Input::Press(key)),
                    Command::Scroll(scroll) => Some(Input::Scroll(scroll)),
                    Command::Tab(tab) => Some(Input::Tab(tab)),
                    Command::Open(alias) => {
                        if let Some(argv) = self.apps.get(&alias) {
                            out.push(Action::Io(IoRequest::Open {
                                id,
                                generation,
                                argv: argv.clone(),
                            }));
                        }
                        None
                    }
                    Command::Dictation => {
                        self.set_state(State::Dictating, now, out);
                        out.push(Action::Stt(SttRequest::StartDictation { generation }));
                        return;
                    }
                    Command::Labels | Command::Click(_) | Command::Stop => None,
                }
            }
        };
        out.extend(input.map(|input| perform(id, generation, input)));
        self.set_state(State::Listening, now, out);
    }

    fn cancel(&mut self, now: Instant, out: &mut Vec<Action>) {
        self.generation.cancel();
        self.labels.clear();
        self.scan_pending = false;
        // Sent even if the core knows of no labels: "stop" must leave a clean screen.
        out.push(Action::X11(X11Request::HideLabels));
        out.push(Action::Stt(SttRequest::SetLabels(Vec::new())));
        out.push(Action::Io(IoRequest::Cancel));
        self.set_state(State::Idle, now, out);
    }

    /// Enters `state`, restarting the listening timeout.
    fn set_state(&mut self, state: State, now: Instant, out: &mut Vec<Action>) {
        self.deadline = (state == State::Listening).then(|| now + self.timeout);
        if self.state != state {
            self.state = state;
            out.push(Action::Stt(SttRequest::SetState(state)));
            out.push(Action::Io(IoRequest::Status(state)));
        }
    }

    /// Hides the labels and ignores any scan in progress.
    fn forget_labels(&mut self, out: &mut Vec<Action>) {
        self.scan_pending = false;
        if !self.labels.is_empty() {
            self.labels.clear();
            out.push(Action::X11(X11Request::HideLabels));
            out.push(Action::Stt(SttRequest::SetLabels(Vec::new())));
        }
    }

    fn next_scan(&mut self) -> u64 {
        self.scans += 1;
        self.scan_pending = true;
        self.scans
    }

    fn dictating(&self, generation: u64) -> bool {
        self.state == State::Dictating && self.generation.is_current(generation)
    }
}

fn perform(id: CommandId, generation: u64, input: Input) -> Action {
    Action::X11(X11Request::Perform {
        id,
        generation,
        input,
    })
}

fn parsed(id: CommandId, command: &Command) -> Action {
    Action::Parsed {
        id,
        kind: command.kind(),
    }
}

fn rejected(id: CommandId, reason: Rejection) -> Action {
    Action::Rejected { id, reason }
}
