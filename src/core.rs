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
    command::{self, Apps, Command, Lang, Preference},
    config::Config,
    labels::{Label, Target, grid},
    messages::{
        Action, ActiveWindowInfo, DesktopEvent, DesktopRequest, Event, Input, IoEvent, IoRequest,
        Notice, Outcome, Rejection, Spoken, SttEvent, SttRequest,
    },
    metrics::CommandId,
    widget::WidgetStatus,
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
    /// Which language wins when the two speech models disagree.
    preference: Preference,
    /// When listening ends. Unset while the user is speaking.
    deadline: Option<Instant>,
    /// When labels shown while idle are hidden.
    labels_deadline: Option<Instant>,
    /// Between `SpeechStarted` and `SpeechEnded`.
    speaking: bool,
    /// The state to return to when dictation ends.
    after_dictation: State,
    /// The window focused when dictation started; text is typed only there.
    dictation_window: Option<u64>,
    labels: Vec<Label>,
    /// The active window, sent by the desktop backend, for scans and grid fallback.
    window: Option<ActiveWindowInfo>,
    /// Whether the overlay currently shows labels or a notice.
    overlay_visible: bool,
    /// Number of the latest scan requested.
    scans: u64,
    scan_pending: bool,
    /// Command waiting for the latest scan, so it can be settled if dropped.
    scan_id: Option<CommandId>,
    /// The command or cloud transcription currently running.
    working: Option<CommandId>,
}

impl Core {
    pub fn new(config: &Config, generation: Generation) -> Self {
        Self {
            state: State::Idle,
            generation,
            apps: config.apps.clone(),
            timeout: config.listening_timeout,
            min_confidence: config.min_confidence,
            preference: Preference {
                labels: None,
                last: None,
                primary: config.primary_language,
            },
            deadline: None,
            labels_deadline: None,
            speaking: false,
            after_dictation: State::Idle,
            dictation_window: None,
            labels: Vec::new(),
            window: None,
            overlay_visible: false,
            scans: 0,
            scan_pending: false,
            scan_id: None,
            working: None,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// What the floating logo shows right now.
    pub fn widget_status(&self) -> WidgetStatus {
        if self.working.is_some() {
            WidgetStatus::Working
        } else {
            match self.state {
                State::Idle => WidgetStatus::Idle,
                State::Listening => WidgetStatus::Listening,
                State::Dictating => WidgetStatus::Dictating,
            }
        }
    }

    pub fn is_working(&self) -> bool {
        self.working.is_some()
    }

    /// Marks `id` as the running command or cloud transcription.
    fn start_working(&mut self, id: CommandId) {
        self.working = Some(id);
    }

    /// Clears the working state only if `id` is still the running command, so a
    /// late completion from an older command cannot clear a newer one.
    fn finish_working(&mut self, id: CommandId) {
        if self.working == Some(id) {
            self.working = None;
        }
    }

    fn clear_working(&mut self) {
        self.working = None;
    }

    /// When the loop must send [`Event::Tick`], if ever.
    pub fn deadline(&self) -> Option<Instant> {
        // Never both: one belongs to listening, the other to idle.
        self.deadline.or(self.labels_deadline)
    }

    /// Applies one event and returns what to do, in order.
    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        // Checked on every event, so a late tick cannot extend a timeout.
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            self.forget_labels(&mut out);
            self.set_state(State::Idle, now, &mut out);
        }
        match event {
            Event::Tick => {}
            Event::Desktop(DesktopEvent::Done { id, .. } | DesktopEvent::Cancelled { id }) => {
                self.finish_working(id);
            }
            Event::Stt(event) => self.stt(event, now, &mut out),
            Event::Desktop(DesktopEvent::Hotkey) => match self.state {
                State::Idle => self.set_state(State::Listening, now, &mut out),
                State::Listening | State::Dictating => self.cancel(now, &mut out),
            },
            Event::Desktop(DesktopEvent::Stop) => self.cancel(now, &mut out),
            // The typed box is modal UI: opening it activates listening without
            // toggling, and cancelling it stops everything and returns to idle.
            Event::Desktop(DesktopEvent::TypedBox { open: true }) => {
                if self.state == State::Dictating {
                    self.cancel(now, &mut out);
                }
                self.set_state(State::Listening, now, &mut out);
            }
            Event::Desktop(DesktopEvent::TypedBox { open: false }) => self.cancel(now, &mut out),
            Event::Desktop(DesktopEvent::ActiveWindow(window)) => self.window = Some(window),
            Event::Desktop(DesktopEvent::Typed { id, text })
            | Event::Io(IoEvent::Typed { id, text }) => self.typed(id, &text, now, &mut out),
            Event::Io(IoEvent::OpenBox { id }) => self.open_box(id, now, &mut out),
            Event::Desktop(DesktopEvent::WindowChanged) => self.forget_labels(&mut out),
            Event::Desktop(DesktopEvent::UseHerdr {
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
                } else {
                    out.push(Action::Cancelled {
                        id,
                        reason: Rejection::Stale,
                    });
                }
            }
            Event::Desktop(DesktopEvent::Notice {
                id,
                generation,
                notice,
            }) => {
                if self.generation.is_current(generation) {
                    self.show_notice(id, generation, notice, now, &mut out);
                } else {
                    out.push(Action::Cancelled {
                        id,
                        reason: Rejection::Stale,
                    });
                }
            }
            Event::Io(IoEvent::HerdrDone { id, generation, ok }) => {
                if self.generation.is_current(generation) {
                    if ok {
                        self.finish_working(id);
                        out.push(Action::Finished {
                            id,
                            outcome: Outcome::Executed("tab"),
                        });
                    } else {
                        self.show_notice(id, generation, Notice::HerdrFailed, now, &mut out);
                    }
                } else {
                    out.push(Action::Cancelled {
                        id,
                        reason: Rejection::Stale,
                    });
                }
            }
            Event::Io(IoEvent::Scanned {
                id,
                generation,
                scan,
                labels,
                browser,
            }) => {
                let wanted = self.scan_pending && scan == self.scans;
                if wanted && self.generation.is_current(generation) {
                    self.scan_pending = false;
                    self.scan_id = None;
                    if browser && !labels.is_empty() {
                        // The extension drew these itself; keep the overlay hidden and
                        // remember the targets for `click <number>`.
                        self.labels = labels;
                        self.overlay_visible = false;
                        self.labels_deadline = None;
                        self.finish_working(id);
                        let numbers = self.labels.iter().map(|label| label.number).collect();
                        out.push(Action::Stt(SttRequest::SetLabels(numbers)));
                        out.push(Action::Finished {
                            id,
                            outcome: Outcome::Labels {
                                count: self.labels.len(),
                            },
                        });
                        self.set_state(self.state, now, &mut out);
                        if self.state == State::Idle && !self.labels.is_empty() {
                            self.labels_deadline = Some(now + self.timeout);
                        }
                        return out;
                    }
                    let (labels, notice) = if labels.is_empty() {
                        match self.window.as_ref() {
                            Some(window) if is_terminal_class(&window.class) => {
                                (Vec::new(), Some(Notice::Terminal))
                            }
                            Some(window) => (grid::cells(window.geometry, 0), None),
                            None => (Vec::new(), None),
                        }
                    } else {
                        (labels, None)
                    };
                    self.labels = labels;
                    self.overlay_visible = !self.labels.is_empty() || notice.is_some();
                    if !self.overlay_visible {
                        self.finish_working(id);
                    }
                    let numbers = self.labels.iter().map(|label| label.number).collect();
                    out.push(Action::Desktop(DesktopRequest::ShowLabels {
                        id,
                        generation,
                        labels: self.labels.clone(),
                        notice,
                    }));
                    out.push(Action::Stt(SttRequest::SetLabels(numbers)));
                    // The user gets the whole timeout to read the labels.
                    self.set_state(self.state, now, &mut out);
                    if self.state == State::Idle && self.overlay_visible {
                        self.labels_deadline = Some(now + self.timeout);
                    }
                }
            }
            Event::Io(IoEvent::Transcribed {
                id,
                generation,
                text,
                ..
            }) => {
                if self.dictating(generation) {
                    let window = self.dictation_window;
                    self.set_state(self.after_dictation, now, &mut out);
                    out.push(match text.and_then(|text| command::typable(&text.0)) {
                        Some(text) => {
                            self.start_working(id);
                            perform(id, generation, window, Input::TypeInWindow { text, window })
                        }
                        None => {
                            self.finish_working(id);
                            rejected(id, Rejection::DictationFailed)
                        }
                    });
                }
            }
            Event::Io(IoEvent::DictationUnavailable { generation, notice }) => {
                if self.dictating(generation) {
                    self.dictation_unavailable(notice, now, &mut out);
                }
            }
            Event::Io(IoEvent::BrowserActivated { id, generation, ok }) => {
                if self.generation.is_current(generation) {
                    self.finish_working(id);
                    out.push(if ok {
                        Action::Finished {
                            id,
                            outcome: Outcome::Clicked,
                        }
                    } else {
                        Action::Rejected {
                            id,
                            reason: Rejection::ClickFailed,
                        }
                    });
                } else {
                    out.push(Action::Cancelled {
                        id,
                        reason: Rejection::Stale,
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
            // Tracked in every state: the wake word is heard while still idle.
            SttEvent::SpeechStarted => {
                self.speaking = true;
                self.deadline = None;
            }
            SttEvent::SpeechEnded => {
                self.speaking = false;
                self.set_state(self.state, now, out);
            }
            SttEvent::Heard {
                id,
                generation,
                candidates,
                times: _,
            } => {
                let found = command::resolve(
                    &candidates,
                    &self.apps,
                    self.min_confidence,
                    self.preference,
                );
                match found {
                    None => out.push(rejected(id, Rejection::NotACommand)),
                    // Stop applies in every state, even if heard before a cancel.
                    Some(choice) if choice.command == Command::Stop => {
                        out.push(parsed(id, &Command::Stop));
                        self.cancel(now, out);
                    }
                    Some(_) if !self.generation.is_current(generation) => {
                        out.push(rejected(id, Rejection::Stale));
                    }
                    Some(_) if self.state != State::Listening => {
                        out.push(rejected(id, Rejection::NotListening));
                    }
                    Some(choice) => {
                        let lang = candidates[choice.index].lang;
                        if choice.unambiguous {
                            self.preference.last = Some(lang);
                        }
                        if choice.command == Command::Labels {
                            self.preference.labels = Some(lang);
                        }
                        self.run(id, choice.command, now, out);
                    }
                }
            }
            SttEvent::DictationAudio {
                id,
                generation,
                audio,
                times: _,
            } => {
                if self.dictating(generation) {
                    self.start_working(id);
                    out.push(Action::Parsed {
                        id,
                        kind: "dictation_audio",
                    });
                    out.push(Action::Io(IoRequest::Transcribe {
                        id,
                        generation,
                        audio,
                    }));
                }
            }
            SttEvent::DictationFailed { generation } => {
                if self.dictating(generation) {
                    self.clear_working();
                    self.set_state(self.after_dictation, now, out);
                }
            }
        }
    }

    /// Opens the typed-command box and activates listening like the box hotkey did.
    fn open_box(&mut self, id: CommandId, now: Instant, out: &mut Vec<Action>) {
        if self.state == State::Dictating {
            self.cancel(now, out);
        }
        let generation = self.generation.current();
        out.push(Action::Parsed { id, kind: "box" });
        out.push(Action::Desktop(DesktopRequest::OpenBox { id, generation }));
        self.set_state(State::Listening, now, out);
    }

    /// A typed command is explicit, so it also works while idle. It never starts
    /// listening: only the wake word or the hotkey turns voice commands on.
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
            Some(command) => {
                if command == Command::Labels {
                    let english = command::fold(&text.0) == "labels";
                    self.preference.labels = Some(if english { Lang::En } else { Lang::Es });
                }
                self.run(id, command, now, out);
            }
        }
    }

    fn run(&mut self, id: CommandId, command: Command, now: Instant, out: &mut Vec<Action>) {
        let generation = self.generation.current();
        out.push(parsed(id, &command));
        let mut works = true;
        let input = match command {
            Command::Labels => {
                self.forget_labels(out);
                let scan = self.next_scan(id, out);
                out.push(Action::Io(IoRequest::Scan {
                    id,
                    generation,
                    scan,
                    window: self.window.clone(),
                }));
                None
            }
            Command::Click(number) => {
                let found = self.labels.iter().find(|l| l.number == number.value);
                let Some(label) = found.copied() else {
                    out.push(rejected(id, Rejection::UnknownLabel));
                    return;
                };
                match label.target {
                    Target::Browser { element } => {
                        // The extension clears its own labels when it activates.
                        self.forget_labels_keep_browser(out);
                        out.push(Action::Io(IoRequest::Activate {
                            id,
                            generation,
                            element,
                        }));
                        None
                    }
                    target => {
                        // Hidden first, so the click cannot hit the overlay's own redraw.
                        self.forget_labels(out);
                        match target {
                            Target::Point => {
                                let (x, y) = label.rect.center();
                                Some(Input::Click { x, y })
                            }
                            Target::Zoom { level } => {
                                let scan = self.next_scan(id, out);
                                out.push(Action::Io(IoRequest::ZoomGrid {
                                    id,
                                    generation,
                                    scan,
                                    area: label.rect,
                                    level,
                                }));
                                None
                            }
                            Target::Browser { .. } => None,
                        }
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
                        works = false;
                        if let Some(argv) = self.apps.get(&alias) {
                            out.push(Action::Io(IoRequest::Open {
                                id,
                                generation,
                                argv: crate::config::chrome_argv(argv),
                            }));
                        }
                        None
                    }
                    Command::Dictation => {
                        self.clear_working();
                        self.after_dictation = self.state;
                        self.dictation_window = self.window.as_ref().map(|window| window.window);
                        self.set_state(State::Dictating, now, out);
                        out.push(Action::Stt(SttRequest::StartDictation { generation }));
                        out.push(Action::Io(IoRequest::PrepareDictation { generation }));
                        return;
                    }
                    Command::Labels | Command::Click(_) | Command::Stop => None,
                }
            }
        };
        if works {
            self.start_working(id);
        }
        let window = self.window.as_ref().map(|window| window.window);
        out.extend(input.map(|input| perform(id, generation, window, input)));
        // Restarts the timeout if listening; an idle core stays idle.
        self.set_state(self.state, now, out);
    }

    fn cancel(&mut self, now: Instant, out: &mut Vec<Action>) {
        self.clear_working();
        self.generation.cancel();
        self.labels.clear();
        self.overlay_visible = false;
        self.labels_deadline = None;
        self.abandon_scan(out);
        // Sent even if the core knows of no labels: "stop" must leave a clean screen.
        out.push(Action::Desktop(DesktopRequest::HideLabels));
        out.push(Action::Stt(SttRequest::SetLabels(Vec::new())));
        out.push(Action::Io(IoRequest::Cancel));
        self.set_state(State::Idle, now, out);
    }

    /// Leaves dictation with a fixed notice; local commands keep working.
    fn dictation_unavailable(&mut self, notice: Notice, now: Instant, out: &mut Vec<Action>) {
        self.clear_working();
        self.generation.cancel();
        self.abandon_scan(out);
        self.labels.clear();
        self.overlay_visible = true;
        self.labels_deadline = None;
        let generation = self.generation.current();
        out.push(Action::Desktop(DesktopRequest::ShowLabels {
            id: CommandId::next(),
            generation,
            labels: Vec::new(),
            notice: Some(notice),
        }));
        out.push(Action::Stt(SttRequest::SetLabels(Vec::new())));
        self.set_state(self.after_dictation, now, out);
        if self.state == State::Idle {
            self.labels_deadline = Some(now + self.timeout);
        }
    }

    /// Enters `state`, restarting the listening timeout unless the user is speaking.
    fn set_state(&mut self, state: State, now: Instant, out: &mut Vec<Action>) {
        let listening = state == State::Listening;
        self.deadline = (listening && !self.speaking).then(|| now + self.timeout);
        if listening {
            // The labels now expire with the listening timeout.
            self.labels_deadline = None;
        }
        if self.state != state {
            self.state = state;
            out.push(Action::Stt(SttRequest::SetState(state)));
            out.push(Action::Io(IoRequest::Status(state)));
        }
    }

    /// Hides the labels and ignores any scan in progress.
    fn forget_labels(&mut self, out: &mut Vec<Action>) {
        self.forget_labels_with(out, true);
    }

    /// Like [`Core::forget_labels`], but leaves the browser labels to be cleared
    /// by the extension itself, as its own activation does.
    fn forget_labels_keep_browser(&mut self, out: &mut Vec<Action>) {
        self.forget_labels_with(out, false);
    }

    fn forget_labels_with(&mut self, out: &mut Vec<Action>, clear_browser: bool) {
        self.abandon_scan(out);
        self.labels_deadline = None;
        let browser = self
            .labels
            .iter()
            .any(|label| matches!(label.target, Target::Browser { .. }));
        if self.overlay_visible || !self.labels.is_empty() {
            self.labels.clear();
            self.overlay_visible = false;
            out.push(Action::Desktop(DesktopRequest::HideLabels));
            out.push(Action::Stt(SttRequest::SetLabels(Vec::new())));
            if clear_browser && browser {
                out.push(Action::Io(IoRequest::ClearBrowser));
            }
        }
    }

    /// Drops any scan still waiting and tells the runtime so a `dilo cmd`
    /// client does not wait forever.
    fn abandon_scan(&mut self, out: &mut Vec<Action>) {
        let pending = self.scan_pending;
        self.scan_pending = false;
        if let Some(id) = self.scan_id.take()
            && pending
        {
            // The scan was this command's last step, so it is no longer running.
            // A replacing command sets its own working id after this returns.
            self.finish_working(id);
            out.push(Action::Cancelled {
                id,
                reason: Rejection::Stale,
            });
        }
    }

    fn next_scan(&mut self, id: CommandId, out: &mut Vec<Action>) -> u64 {
        self.abandon_scan(out);
        self.scans += 1;
        self.scan_pending = true;
        self.scan_id = Some(id);
        self.scans
    }

    /// Shows a short notice in place of any labels and marks its command as done.
    fn show_notice(
        &mut self,
        id: CommandId,
        generation: u64,
        notice: Notice,
        now: Instant,
        out: &mut Vec<Action>,
    ) {
        self.abandon_scan(out);
        self.labels.clear();
        self.overlay_visible = true;
        self.labels_deadline = None;
        out.push(Action::Desktop(DesktopRequest::ShowLabels {
            id,
            generation,
            labels: Vec::new(),
            notice: Some(notice),
        }));
        out.push(Action::Stt(SttRequest::SetLabels(Vec::new())));
        if self.state == State::Idle {
            self.labels_deadline = Some(now + self.timeout);
        }
    }

    fn dictating(&self, generation: u64) -> bool {
        self.state == State::Dictating && self.generation.is_current(generation)
    }
}

/// Window classes that are terminals and never get labels. On Wayland the class is the
/// app ID, which is often a reverse domain name.
pub fn is_terminal_class(class: &str) -> bool {
    matches!(
        class.to_ascii_lowercase().as_str(),
        "ptyxis"
            | "org.gnome.ptyxis"
            | "gnome-terminal"
            | "org.gnome.terminal"
            | "gnome-terminal-server"
            | "org.gnome.console"
            | "xfce4-terminal"
            | "xterm"
            | "uxterm"
            | "alacritty"
            | "kitty"
            | "foot"
            | "footclient"
            | "org.wezfurlong.wezterm"
            | "tilix"
            | "com.gexperts.tilix"
            | "konsole"
            | "org.kde.konsole"
    )
}

fn perform(id: CommandId, generation: u64, window: Option<u64>, input: Input) -> Action {
    Action::Desktop(DesktopRequest::Perform {
        id,
        generation,
        window,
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
