use std::time::{Duration, Instant};

use dilo::{
    command::{Lang, Recognition, Tab},
    config::Config,
    core::{Core, Generation, State},
    labels::{Label, Rect, Target},
    messages::{
        Action, Audio, Event, Input, IoEvent, IoRequest, Rejection, SpeechTimes, Spoken, SttEvent,
        SttRequest, X11Event, X11Request,
    },
    metrics::CommandId,
};

/// A core with a fake clock.
struct Rig {
    core: Core,
    generation: Generation,
    now: Instant,
}

impl Rig {
    fn new() -> Self {
        let generation = Generation::default();
        Self {
            core: Core::new(&Config::default(), generation.clone()),
            generation,
            now: Instant::now(),
        }
    }

    fn send(&mut self, event: Event) -> Vec<Action> {
        self.core.handle(event, self.now)
    }

    fn wait(&mut self, seconds: u64) -> Vec<Action> {
        self.now += Duration::from_secs(seconds);
        self.send(Event::Tick)
    }

    fn wake(&mut self) {
        self.send(Event::Stt(SttEvent::Wake));
    }

    fn hotkey(&mut self) -> Vec<Action> {
        self.send(Event::X11(X11Event::Hotkey))
    }

    /// A phrase whose speech started at `generation`.
    fn say_at(&mut self, generation: u64, text: &str) -> Vec<Action> {
        self.send(Event::Stt(SttEvent::Heard {
            id: CommandId::next(),
            generation,
            candidates: vec![Recognition {
                text: Spoken(text.into()),
                confidence: 1.0,
                lang: Lang::Es,
                engine: "test",
            }],
            times: SpeechTimes {
                speech_end: self.now,
                silence_confirmed: self.now,
                stt_done: self.now,
            },
        }))
    }

    fn say(&mut self, text: &str) -> Vec<Action> {
        self.say_at(self.generation.current(), text)
    }

    fn typed(&mut self, text: &str) -> Vec<Action> {
        self.send(Event::Io(IoEvent::Typed {
            id: CommandId::next(),
            text: Spoken(text.into()),
        }))
    }

    fn scanned(&mut self, generation: u64, scan: u64, labels: &[Label]) -> Vec<Action> {
        self.send(Event::Io(IoEvent::Scanned {
            id: CommandId::next(),
            generation,
            scan,
            labels: labels.to_vec(),
        }))
    }

    fn transcribed(&mut self, generation: u64, text: Option<&str>) -> Vec<Action> {
        self.send(Event::Io(IoEvent::Transcribed {
            id: CommandId::next(),
            generation,
            text: text.map(|t| Spoken(t.into())),
        }))
    }

    fn audio(&mut self, generation: u64) -> Vec<Action> {
        self.send(Event::Stt(SttEvent::DictationAudio {
            id: CommandId::next(),
            generation,
            audio: Audio(vec![0; 4]),
        }))
    }

    /// Wakes, asks for labels and returns them.
    fn show(&mut self, labels: &[Label]) {
        self.wake();
        let actions = self.say("etiquetas");
        let (generation, scan) = scan_of(&actions);
        self.scanned(generation, scan, labels);
    }
}

fn label(number: u32, target: Target) -> Label {
    Label {
        number,
        rect: Rect {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        },
        target,
    }
}

fn scan_of(actions: &[Action]) -> (u64, u64) {
    actions
        .iter()
        .find_map(|action| match action {
            Action::Io(
                IoRequest::Scan {
                    generation, scan, ..
                }
                | IoRequest::ZoomGrid {
                    generation, scan, ..
                },
            ) => Some((*generation, *scan)),
            _ => None,
        })
        .expect("a scan request")
}

fn inputs(actions: &[Action]) -> Vec<Input> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::X11(X11Request::Perform { input, .. }) => Some(input.clone()),
            _ => None,
        })
        .collect()
}

fn shows_labels(actions: &[Action]) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::X11(X11Request::ShowLabels { .. })))
}

fn rejection(actions: &[Action]) -> Option<Rejection> {
    actions.iter().find_map(|action| match action {
        Action::Rejected { reason, .. } => Some(*reason),
        _ => None,
    })
}

#[test]
fn spoken_commands_need_activation() {
    let mut rig = Rig::new();
    let actions = rig.say("enter");
    assert_eq!(rejection(&actions), Some(Rejection::NotListening));
    assert!(inputs(&actions).is_empty());

    rig.wake();
    assert_eq!(inputs(&rig.say("enter")).len(), 1);
    assert_eq!(rig.core.state(), State::Listening);
}

#[test]
fn labels_then_click() {
    let mut rig = Rig::new();
    rig.show(&[label(7, Target::Point)]);
    assert_eq!(
        rejection(&rig.say("clic ocho")),
        Some(Rejection::UnknownLabel)
    );
    let actions = rig.say("clic siete");
    assert_eq!(inputs(&actions), [Input::Click { x: 25, y: 40 }]);
    let hide = actions
        .iter()
        .position(|a| *a == Action::X11(X11Request::HideLabels));
    let click = actions
        .iter()
        .position(|a| matches!(a, Action::X11(X11Request::Perform { .. })));
    assert!(hide < click);
    // The labels are gone.
    assert_eq!(
        rejection(&rig.say("clic siete")),
        Some(Rejection::UnknownLabel)
    );
}

#[test]
fn zoom_and_browser_labels() {
    let mut rig = Rig::new();
    rig.show(&[label(1, Target::Zoom { level: 1 })]);
    let actions = rig.say("clic uno");
    assert!(inputs(&actions).is_empty());
    let (generation, scan) = scan_of(&actions);
    assert!(shows_labels(&rig.scanned(
        generation,
        scan,
        &[label(2, Target::Browser { element: 9 })]
    )));
    let actions = rig.say("clic dos");
    assert!(inputs(&actions).is_empty());
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Io(IoRequest::Activate { element: 9, .. })))
    );
}

#[test]
fn listening_times_out_after_ten_seconds() {
    let mut rig = Rig::new();
    rig.wake();
    assert_eq!(rig.core.deadline(), Some(rig.now + Duration::from_secs(10)));
    rig.wait(9);
    assert_eq!(rig.core.state(), State::Listening);
    rig.wait(1);
    assert_eq!(rig.core.state(), State::Idle);
    assert_eq!(rig.core.deadline(), None);
}

#[test]
fn speech_and_commands_restart_the_timeout() {
    let mut rig = Rig::new();
    rig.wake();
    rig.wait(9);
    rig.say("sube");
    rig.wait(9);
    assert_eq!(rig.core.state(), State::Listening);
    // Noise that is not a command does not.
    rig.say("ruido");
    rig.wait(1);
    assert_eq!(rig.core.state(), State::Idle);
}

#[test]
fn a_phrase_longer_than_the_timeout_still_runs() {
    let mut rig = Rig::new();
    rig.wake();
    rig.wait(1);
    rig.send(Event::Stt(SttEvent::SpeechStarted));
    assert_eq!(rig.core.deadline(), None);
    rig.wait(12);
    assert_eq!(inputs(&rig.say("escribe una frase larga")).len(), 1);
    // Running it does not restart the timer while speech is still active.
    assert_eq!(rig.core.deadline(), None);
    rig.send(Event::Stt(SttEvent::SpeechEnded));
    rig.wait(9);
    assert_eq!(rig.core.state(), State::Listening);
    rig.wait(1);
    assert_eq!(rig.core.state(), State::Idle);
}

#[test]
fn noise_restarts_the_timeout_once_it_ends() {
    let mut rig = Rig::new();
    rig.wake();
    rig.wait(9);
    rig.send(Event::Stt(SttEvent::SpeechStarted));
    rig.wait(30);
    rig.send(Event::Stt(SttEvent::SpeechEnded));
    assert_eq!(rig.core.deadline(), Some(rig.now + Duration::from_secs(10)));
    rig.wait(10);
    assert_eq!(rig.core.state(), State::Idle);
}

#[test]
fn a_wake_word_heard_mid_speech_waits_for_its_end() {
    let mut rig = Rig::new();
    rig.send(Event::Stt(SttEvent::SpeechStarted));
    rig.wake();
    assert_eq!(rig.core.deadline(), None);
    rig.send(Event::Stt(SttEvent::SpeechEnded));
    assert_eq!(rig.core.deadline(), Some(rig.now + Duration::from_secs(10)));
}

#[test]
fn a_late_tick_cannot_extend_listening() {
    let mut rig = Rig::new();
    rig.wake();
    rig.now += Duration::from_secs(11);
    let actions = rig.say("enter");
    assert_eq!(rejection(&actions), Some(Rejection::NotListening));
}

#[test]
fn timeout_hides_labels_and_drops_a_late_scan() {
    let mut rig = Rig::new();
    rig.show(&[label(7, Target::Point)]);
    assert!(rig.wait(10).contains(&Action::X11(X11Request::HideLabels)));

    rig.wake();
    let (generation, scan) = scan_of(&rig.say("etiquetas"));
    rig.wait(10);
    assert!(!shows_labels(&rig.scanned(
        generation,
        scan,
        &[label(7, Target::Point)]
    )));
}

#[test]
fn stop_cancels_from_every_state() {
    for phrase in ["para", "stop"] {
        for state in [State::Idle, State::Listening, State::Dictating] {
            let mut rig = Rig::new();
            if state != State::Idle {
                rig.wake();
            }
            if state == State::Dictating {
                rig.say("dictado");
            }
            assert_eq!(rig.core.state(), state);
            let before = rig.generation.current();
            let actions = rig.say(phrase);
            assert_eq!(rig.core.state(), State::Idle);
            assert_eq!(rig.core.deadline(), None);
            assert!(!rig.generation.is_current(before));
            assert!(actions.contains(&Action::X11(X11Request::HideLabels)));
            assert!(actions.contains(&Action::Io(IoRequest::Cancel)));
        }
    }
}

#[test]
fn typed_stop_and_hotkey_cancel_too() {
    let mut rig = Rig::new();
    rig.wake();
    rig.say("dictado");
    rig.typed("stop");
    assert_eq!(
        (rig.core.state(), rig.generation.current()),
        (State::Idle, 1)
    );

    rig.hotkey();
    assert_eq!(rig.core.state(), State::Listening);
    rig.hotkey();
    assert_eq!(
        (rig.core.state(), rig.generation.current()),
        (State::Idle, 2)
    );
}

#[test]
fn stale_work_is_discarded() {
    let mut rig = Rig::new();
    rig.wake();
    let (old_generation, old_scan) = scan_of(&rig.say("etiquetas"));
    rig.say("para");
    rig.wake();

    // A scan finished after the cancel.
    assert!(!shows_labels(&rig.scanned(
        old_generation,
        old_scan,
        &[label(7, Target::Point)]
    )));
    // Speech that started before it.
    let actions = rig.say_at(old_generation, "enter");
    assert_eq!(rejection(&actions), Some(Rejection::Stale));
    assert!(inputs(&actions).is_empty());
    // A tab request bounced back by the X11 thread.
    let actions = rig.send(Event::X11(X11Event::UseHerdr {
        id: CommandId::next(),
        generation: old_generation,
        tab: Tab::Next,
    }));
    assert!(actions.is_empty());
    // Stop is honored however old it is.
    rig.say_at(old_generation, "stop");
    assert_eq!(rig.core.state(), State::Idle);
}

#[test]
fn only_the_latest_scan_counts() {
    let mut rig = Rig::new();
    rig.wake();
    let (generation, first) = scan_of(&rig.say("etiquetas"));
    let (_, second) = scan_of(&rig.say("etiquetas"));
    let labels = [label(7, Target::Point)];
    assert!(!shows_labels(&rig.scanned(generation, first, &labels)));
    assert!(shows_labels(&rig.scanned(generation, second, &labels)));
    // A duplicate answer is ignored.
    assert!(!shows_labels(&rig.scanned(generation, second, &labels)));
}

#[test]
fn a_window_change_or_another_command_drops_labels() {
    let labels = [label(7, Target::Point)];
    let mut rig = Rig::new();
    rig.show(&labels);
    rig.send(Event::X11(X11Event::WindowChanged));
    assert_eq!(
        rejection(&rig.say("clic siete")),
        Some(Rejection::UnknownLabel)
    );

    let (generation, scan) = scan_of(&rig.say("etiquetas"));
    rig.say("baja");
    assert!(!shows_labels(&rig.scanned(generation, scan, &labels)));
}

#[test]
fn dictation_types_the_text_without_line_breaks() {
    let mut rig = Rig::new();
    rig.wake();
    let actions = rig.say("dictado");
    assert!(actions.contains(&Action::Stt(SttRequest::StartDictation { generation: 0 })));
    // No listening timeout while dictating, and only stop is obeyed.
    rig.wait(60);
    assert_eq!(rig.core.state(), State::Dictating);
    assert!(inputs(&rig.say("enter")).is_empty());
    assert!(inputs(&rig.typed("enter")).is_empty());

    assert!(matches!(
        rig.audio(0)[..],
        [Action::Io(IoRequest::Transcribe { .. })]
    ));
    let actions = rig.transcribed(0, Some("hola\nmundo\n"));
    assert_eq!(inputs(&actions), [Input::Type(Spoken("hola mundo".into()))]);
    assert_eq!(rig.core.state(), State::Listening);
}

#[test]
fn cancelled_dictation_types_nothing() {
    let mut rig = Rig::new();
    rig.wake();
    rig.say("dictado");
    rig.say("para");
    // Even after dictating again.
    rig.wake();
    rig.say("dictado");
    assert!(rig.audio(0).is_empty());
    assert!(rig.transcribed(0, Some("viejo")).is_empty());
    assert_eq!(rig.core.state(), State::Dictating);
}

#[test]
fn failed_dictation_returns_to_listening() {
    let mut rig = Rig::new();
    rig.wake();
    rig.say("dictado");
    assert_eq!(
        rejection(&rig.transcribed(0, None)),
        Some(Rejection::DictationFailed)
    );
    assert_eq!(rig.core.state(), State::Listening);

    rig.say("dictado");
    rig.send(Event::Stt(SttEvent::DictationFailed { generation: 0 }));
    assert_eq!(rig.core.state(), State::Listening);
}

#[test]
fn typed_commands_work_while_idle_without_starting_to_listen() {
    let mut rig = Rig::new();
    assert_eq!(inputs(&rig.typed("baja")).len(), 1);
    assert_eq!(rig.core.state(), State::Idle);
    assert_eq!(rig.core.deadline(), None);
    rig.wait(5);
    let actions = rig.say("cierra pestaña");
    assert_eq!(rejection(&actions), Some(Rejection::NotListening));
    assert!(inputs(&actions).is_empty());
}

#[test]
fn labels_shown_while_idle_expire() {
    let labels = [label(7, Target::Point)];
    let mut rig = Rig::new();
    let (generation, scan) = scan_of(&rig.typed("etiquetas"));
    assert!(shows_labels(&rig.scanned(generation, scan, &labels)));
    assert_eq!(rig.core.state(), State::Idle);
    assert_eq!(rig.core.deadline(), Some(rig.now + Duration::from_secs(10)));
    rig.wait(9);
    assert_eq!(inputs(&rig.typed("clic 7")).len(), 1);
    assert_eq!(rig.core.deadline(), None);

    let (generation, scan) = scan_of(&rig.typed("etiquetas"));
    rig.scanned(generation, scan, &labels);
    assert!(rig.wait(10).contains(&Action::X11(X11Request::HideLabels)));
    assert_eq!(rig.core.deadline(), None);
    assert_eq!(
        rejection(&rig.typed("clic 7")),
        Some(Rejection::UnknownLabel)
    );
}

#[test]
fn typed_dictation_returns_to_idle() {
    let mut rig = Rig::new();
    rig.typed("dictado");
    assert_eq!(rig.core.state(), State::Dictating);
    assert_eq!(inputs(&rig.transcribed(0, Some("hola"))).len(), 1);
    assert_eq!(rig.core.state(), State::Idle);

    rig.typed("dictado");
    rig.send(Event::Stt(SttEvent::DictationFailed { generation: 0 }));
    assert_eq!(rig.core.state(), State::Idle);
}

#[test]
fn debug_output_hides_what_was_said() {
    let mut rig = Rig::new();
    let actions = rig.typed("escribe secreto");
    assert_eq!(inputs(&actions).len(), 1);
    assert!(!format!("{actions:?}").contains("secreto"));
}

/// What both models heard.
fn disagree(rig: &mut Rig, es: &str, en: &str) -> Vec<Action> {
    let heard = |text: &str, lang| Recognition {
        text: Spoken(text.into()),
        confidence: 1.0,
        lang,
        engine: "test",
    };
    let now = rig.now;
    let generation = rig.generation.current();
    rig.send(Event::Stt(SttEvent::Heard {
        id: CommandId::next(),
        generation,
        candidates: vec![heard(es, Lang::Es), heard(en, Lang::En)],
        times: SpeechTimes {
            speech_end: now,
            silence_confirmed: now,
            stt_done: now,
        },
    }))
}

fn kind(actions: &[Action]) -> Option<&'static str> {
    actions.iter().find_map(|action| match action {
        Action::Parsed { kind, .. } => Some(*kind),
        _ => None,
    })
}

#[test]
fn the_last_unambiguous_language_settles_conflicts() {
    let mut rig = Rig::new();
    rig.wake();
    // Spanish is the primary language.
    assert_eq!(
        kind(&disagree(&mut rig, "sube", "next tab")),
        Some("scroll")
    );
    disagree(&mut rig, "[unk]", "delete");
    assert_eq!(kind(&disagree(&mut rig, "sube", "next tab")), Some("tab"));
    // That conflict was not proof of English, and this is of Spanish.
    disagree(&mut rig, "borra", "[unk]");
    assert_eq!(
        kind(&disagree(&mut rig, "sube", "next tab")),
        Some("scroll")
    );
}

#[test]
fn the_language_that_showed_the_labels_settles_numbers() {
    let labels = [label(1, Target::Zoom { level: 0 }), label(2, Target::Point)];
    let clicked = |actions: &[Action]| !inputs(actions).is_empty();
    let mut rig = Rig::new();
    // "etiquetas": Spanish, also after zooming into a grid cell.
    rig.show(&labels);
    let zoom = disagree(&mut rig, "clic uno", "click two");
    let (generation, scan) = scan_of(&zoom);
    rig.scanned(generation, scan, &labels);
    assert!(clicked(&disagree(&mut rig, "clic dos", "click one")));

    // "labels": English, although Spanish was the last unambiguous language.
    let (generation, scan) = scan_of(&rig.typed("labels"));
    rig.scanned(generation, scan, &labels);
    assert!(clicked(&disagree(&mut rig, "clic uno", "click two")));

    // A number that is not on screen is no reason to run the other one.
    rig.show(&labels);
    let actions = disagree(&mut rig, "clic nueve", "click two");
    assert!(matches!(
        actions[..],
        [
            Action::Parsed { .. },
            Action::Rejected {
                reason: Rejection::UnknownLabel,
                ..
            }
        ]
    ));
}
