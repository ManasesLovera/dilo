use std::time::{Duration, Instant};

use dilo::{
    command::{Key, Lang, Recognition, Tab},
    config::Config,
    core::{Core, Generation, State},
    labels::{Label, Rect, Target, grid},
    messages::{
        Action, ActiveWindowInfo, Audio, DesktopEvent, DesktopRequest, Event, Input, IoEvent,
        IoRequest, Notice, Outcome, Rejection, SpeechTimes, Spoken, SttEvent, SttRequest,
    },
    metrics::CommandId,
    widget::WidgetStatus,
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
        self.send(Event::Desktop(DesktopEvent::Hotkey))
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
            browser: false,
        }))
    }

    fn transcribed(&mut self, generation: u64, text: Option<&str>) -> Vec<Action> {
        self.send(Event::Io(IoEvent::Transcribed {
            id: CommandId::next(),
            generation,
            text: text.map(|t| Spoken(t.into())),
            first_byte: None,
            response_done: None,
        }))
    }

    fn audio(&mut self, generation: u64) -> Vec<Action> {
        let now = self.now;
        self.send(Event::Stt(SttEvent::DictationAudio {
            id: CommandId::next(),
            generation,
            audio: Audio(vec![0; 4]),
            times: SpeechTimes {
                speech_end: now,
                silence_confirmed: now,
                stt_done: now,
            },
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
            Action::Desktop(DesktopRequest::Perform { input, .. }) => Some(input.clone()),
            _ => None,
        })
        .collect()
}

fn shows_labels(actions: &[Action]) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::Desktop(DesktopRequest::ShowLabels { .. })))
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
        .position(|a| *a == Action::Desktop(DesktopRequest::HideLabels));
    let click = actions
        .iter()
        .position(|a| matches!(a, Action::Desktop(DesktopRequest::Perform { .. })));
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
    assert!(
        rig.wait(10)
            .contains(&Action::Desktop(DesktopRequest::HideLabels))
    );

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
            assert!(actions.contains(&Action::Desktop(DesktopRequest::HideLabels)));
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
    // A tab request bounced back by the X11 thread settles its waiting client.
    let id = CommandId::next();
    let actions = rig.send(Event::Desktop(DesktopEvent::UseHerdr {
        id,
        generation: old_generation,
        tab: Tab::Next,
    }));
    assert_eq!(
        actions,
        [Action::Cancelled {
            id,
            reason: Rejection::Stale,
        }]
    );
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
    rig.send(Event::Desktop(DesktopEvent::WindowChanged));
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
        [
            Action::Parsed {
                kind: "dictation_audio",
                ..
            },
            Action::Io(IoRequest::Transcribe { .. })
        ]
    ));
    let actions = rig.transcribed(0, Some("hola\nmundo\n"));
    assert_eq!(
        inputs(&actions),
        [Input::TypeInWindow {
            text: Spoken("hola mundo".into()),
            window: None,
        }]
    );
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
    assert!(
        rig.wait(10)
            .contains(&Action::Desktop(DesktopRequest::HideLabels))
    );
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

fn window(class: &str, geometry: Rect) -> Event {
    Event::Desktop(DesktopEvent::ActiveWindow(ActiveWindowInfo {
        pid: 42,
        class: class.into(),
        geometry,
        window: 42,
        surface: None,
    }))
}

fn shown_labels(actions: &[Action]) -> Option<(&[Label], Option<Notice>)> {
    actions.iter().find_map(|action| match action {
        Action::Desktop(DesktopRequest::ShowLabels { labels, notice, .. }) => {
            Some((labels.as_slice(), *notice))
        }
        _ => None,
    })
}

#[test]
fn empty_scan_falls_back_to_grid_over_the_active_window() {
    let mut rig = Rig::new();
    let area = Rect {
        x: 100,
        y: 50,
        width: 800,
        height: 600,
    };
    rig.send(window("Editor", area));
    let (generation, scan) = scan_of(&rig.typed("etiquetas"));
    let actions = rig.scanned(generation, scan, &[]);
    let (labels, notice) = shown_labels(&actions).expect("grid labels shown");
    assert_eq!(notice, None);
    assert_eq!(labels.len(), 48);
    assert_eq!(labels[0].rect, grid::cells(area, 0)[0].rect);
    assert_eq!(labels[0].target, Target::Zoom { level: 1 });

    // Zoom into cell 1 twice, then click the third-level cell.
    let actions = rig.typed("clic 1");
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Io(IoRequest::ZoomGrid { area: a, level: 1, .. }) if *a == labels[0].rect
    )));
    let (generation, scan) = scan_of(&actions);
    let actions = rig.scanned(generation, scan, &grid::cells(labels[0].rect, 1));
    let (level1, _) = shown_labels(&actions).expect("level 1 grid");
    assert_eq!(level1.len(), 12);
    assert_eq!(level1[0].target, Target::Zoom { level: 2 });

    let actions = rig.typed("clic 1");
    let (generation, scan) = scan_of(&actions);
    let actions = rig.scanned(generation, scan, &grid::cells(level1[0].rect, 2));
    let (level2, _) = shown_labels(&actions).expect("level 2 grid");
    assert_eq!(level2.len(), 9);
    assert_eq!(level2[0].target, Target::Point);

    let actions = rig.typed("clic 1");
    let (x, y) = level2[0].rect.center();
    assert_eq!(inputs(&actions), [Input::Click { x, y }]);
}

#[test]
fn terminals_get_a_notice_instead_of_a_grid() {
    let mut rig = Rig::new();
    rig.send(window(
        "Ptyxis",
        Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
    ));
    let (generation, scan) = scan_of(&rig.typed("etiquetas"));
    let actions = rig.scanned(generation, scan, &[]);
    let (labels, notice) = shown_labels(&actions).expect("notice shown");
    assert!(labels.is_empty());
    assert_eq!(notice, Some(Notice::Terminal));
    assert_eq!(
        rejection(&rig.typed("clic 1")),
        Some(Rejection::UnknownLabel)
    );
    // The notice is hidden when the idle timeout expires.
    assert!(
        rig.wait(10)
            .contains(&Action::Desktop(DesktopRequest::HideLabels))
    );
}

#[test]
fn typed_box_activates_listening_and_cancelling_stops_everything() {
    let mut rig = Rig::new();
    let opened = rig.send(Event::Desktop(DesktopEvent::TypedBox { open: true }));
    assert_eq!(rig.core.state(), State::Listening);
    assert!(
        opened
            .iter()
            .any(|action| matches!(action, Action::Io(IoRequest::Status(State::Listening))))
    );
    let before = rig.generation.current();
    let closed = rig.send(Event::Desktop(DesktopEvent::TypedBox { open: false }));
    assert_eq!(rig.core.state(), State::Idle);
    assert_ne!(rig.generation.current(), before);
    assert!(closed.contains(&Action::Desktop(DesktopRequest::HideLabels)));
    assert!(closed.contains(&Action::Io(IoRequest::Cancel)));
    // Opening from Dictating also cancels it first.
    rig.typed("dictado");
    assert_eq!(rig.core.state(), State::Dictating);
    rig.send(Event::Desktop(DesktopEvent::TypedBox { open: true }));
    assert_eq!(rig.core.state(), State::Listening);
}

#[test]
fn open_box_request_activates_listening_like_the_box_hotkey_did() {
    let mut rig = Rig::new();
    let actions = rig.send(Event::Io(IoEvent::OpenBox {
        id: CommandId::next(),
    }));
    assert_eq!(rig.core.state(), State::Listening);
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Desktop(DesktopRequest::OpenBox { .. })))
    );
    assert!(actions.contains(&Action::Stt(SttRequest::SetState(State::Listening))));
    // From Dictating it cancels first.
    rig.wake();
    rig.say("dictado");
    assert_eq!(rig.core.state(), State::Dictating);
    let actions = rig.send(Event::Io(IoEvent::OpenBox {
        id: CommandId::next(),
    }));
    assert!(actions.contains(&Action::Desktop(DesktopRequest::HideLabels)));
    assert_eq!(rig.core.state(), State::Listening);
}

#[test]
fn opening_chrome_adds_the_accessibility_flag() {
    let apps = Config::default().apps;
    assert!(
        apps["navegador"]
            .iter()
            .any(|arg| arg == dilo::config::CHROME_ACCESSIBILITY_FLAG)
    );
    let mut rig = Rig::new();
    let actions = rig.typed("abre navegador");
    let argv = actions
        .iter()
        .find_map(|action| match action {
            Action::Io(IoRequest::Open { argv, .. }) => Some(argv),
            _ => None,
        })
        .expect("open request");
    assert!(
        argv.iter()
            .any(|arg| arg == dilo::config::CHROME_ACCESSIBILITY_FLAG)
    );
    let mut custom: Vec<String> = vec!["/usr/bin/google-chrome".into(), "--new-window".into()];
    assert!(
        dilo::config::chrome_argv(&custom)
            .ends_with(&[dilo::config::CHROME_ACCESSIBILITY_FLAG.to_owned()])
    );
    custom.push(dilo::config::CHROME_ACCESSIBILITY_FLAG.into());
    assert_eq!(dilo::config::chrome_argv(&custom), custom);
    let firefox: Vec<String> = vec!["firefox".into()];
    assert_eq!(dilo::config::chrome_argv(&firefox), firefox);
}

fn parsed_id(actions: &[Action], kind: &str) -> dilo::metrics::CommandId {
    actions
        .iter()
        .find_map(|action| match action {
            Action::Parsed {
                id,
                kind: action_kind,
            } if *action_kind == kind => Some(*id),
            _ => None,
        })
        .expect("parsed command id")
}

fn cancelled(actions: &[Action], id: dilo::metrics::CommandId) -> bool {
    actions.iter().any(|action| {
        matches!(
            action,
            Action::Cancelled {
                id: cancelled_id,
                reason: Rejection::Stale,
            } if *cancelled_id == id
        )
    })
}

#[test]
fn superseded_scans_and_dropped_scans_settle_their_commands() {
    let mut rig = Rig::new();
    let first = rig.typed("etiquetas");
    let first_id = parsed_id(&first, "labels");
    let second = rig.typed("etiquetas");
    assert!(cancelled(&second, first_id));
    let second_id = parsed_id(&second, "labels");

    // A window change drops the waiting scan too.
    let dropped = rig.send(Event::Desktop(DesktopEvent::WindowChanged));
    assert!(cancelled(&dropped, second_id));

    // Cancelling the typed box drops a waiting scan.
    let third = rig.typed("etiquetas");
    let third_id = parsed_id(&third, "labels");
    let closed = rig.send(Event::Desktop(DesktopEvent::TypedBox { open: false }));
    assert!(cancelled(&closed, third_id));

    // A later scan answer for a superseded request is ignored, and the latest
    // one still shows labels.
    let fourth = rig.typed("etiquetas");
    let fourth_id = parsed_id(&fourth, "labels");
    let (generation, scan) = scan_of(&fourth);
    let fifth = rig.typed("etiquetas");
    assert!(cancelled(&fifth, fourth_id));
    let (new_generation, new_scan) = scan_of(&fifth);
    let labels = [label(1, Target::Point)];
    assert!(!shows_labels(&rig.scanned(generation, scan, &labels)));
    assert!(shows_labels(&rig.scanned(
        new_generation,
        new_scan,
        &labels
    )));
}

#[test]
fn timeout_settles_a_pending_scan() {
    let mut rig = Rig::new();
    rig.wake();
    let actions = rig.typed("etiquetas");
    let id = parsed_id(&actions, "labels");
    let timeout = rig.wait(10);
    assert!(cancelled(&timeout, id));
}

#[test]
fn keys_delete_and_tabs_work_in_both_languages() {
    let mut rig = Rig::new();
    let table = [
        ("enter", Input::Press(Key::Enter)),
        ("tab", Input::Press(Key::Tab)),
        ("escape", Input::Press(Key::Escape)),
        ("flecha arriba", Input::Press(Key::ArrowUp)),
        ("arrow up", Input::Press(Key::ArrowUp)),
        ("flecha abajo", Input::Press(Key::ArrowDown)),
        ("arrow down", Input::Press(Key::ArrowDown)),
        ("control c", Input::Press(Key::CtrlC)),
        ("borra", Input::DeleteWord),
        ("delete", Input::DeleteWord),
        ("siguiente pestaña", Input::Tab(Tab::Next)),
        ("next tab", Input::Tab(Tab::Next)),
        ("pestaña anterior", Input::Tab(Tab::Previous)),
        ("previous tab", Input::Tab(Tab::Previous)),
        ("cierra pestaña", Input::Tab(Tab::Close)),
        ("close tab", Input::Tab(Tab::Close)),
    ];
    for (phrase, expected) in table {
        let actions = rig.typed(phrase);
        assert_eq!(inputs(&actions), [expected], "{phrase:?}");
    }
}

#[test]
fn voice_free_text_keeps_the_text_without_the_command_word() {
    let mut rig = Rig::new();
    rig.wake();
    let spanish = rig.say("escribe hola mundo");
    assert_eq!(inputs(&spanish), [Input::Type(Spoken("hola mundo".into()))]);
    let english = rig.say("type hello world");
    assert_eq!(
        inputs(&english),
        [Input::Type(Spoken("hello world".into()))]
    );
}

#[test]
fn herdr_requests_forward_and_uncertainty_shows_a_notice() {
    let mut rig = Rig::new();
    let id = CommandId::next();
    let generation = rig.generation.current();
    let actions = rig.send(Event::Desktop(DesktopEvent::UseHerdr {
        id,
        generation,
        tab: Tab::Close,
    }));
    assert!(matches!(
        actions[..],
        [Action::Io(IoRequest::HerdrTab {
            id: got,
            generation: got_generation,
            tab: Tab::Close,
        })] if got == id && got_generation == generation
    ));

    let actions = rig.send(Event::Desktop(DesktopEvent::Notice {
        id: CommandId::next(),
        generation,
        notice: Notice::HerdrUncertain,
    }));
    let (labels, notice) = shown_labels(&actions).expect("uncertain notice shown");
    assert!(labels.is_empty());
    assert_eq!(notice, Some(Notice::HerdrUncertain));
    assert!(!inputs(&actions).contains(&Input::Tab(Tab::Close)));
}

#[test]
fn herdr_results_settle_or_show_a_notice_and_stale_results_cancel() {
    let mut rig = Rig::new();
    let id = CommandId::next();
    let generation = rig.generation.current();
    let done = rig.send(Event::Io(IoEvent::HerdrDone {
        id,
        generation,
        ok: true,
    }));
    assert!(matches!(
        done[..],
        [Action::Finished {
            id: got,
            outcome: Outcome::Executed("tab"),
        }] if got == id
    ));
    let failed = rig.send(Event::Io(IoEvent::HerdrDone {
        id: CommandId::next(),
        generation,
        ok: false,
    }));
    let (labels, notice) = shown_labels(&failed).expect("failed notice shown");
    assert!(labels.is_empty());
    assert_eq!(notice, Some(Notice::HerdrFailed));

    assert_eq!(
        rig.send(Event::Io(IoEvent::HerdrDone {
            id,
            generation: generation + 1,
            ok: true,
        })),
        [Action::Cancelled {
            id,
            reason: Rejection::Stale,
        }]
    );
    let notice_id = CommandId::next();
    assert_eq!(
        rig.send(Event::Desktop(DesktopEvent::Notice {
            id: notice_id,
            generation: generation + 1,
            notice: Notice::HerdrFailed,
        })),
        [Action::Cancelled {
            id: notice_id,
            reason: Rejection::Stale,
        }]
    );
}

#[test]
fn hotkey_cancel_settles_a_herdr_action_that_returns_late() {
    let mut rig = Rig::new();
    rig.wake();
    let id = CommandId::next();
    let generation = rig.generation.current();
    let actions = rig.send(Event::Desktop(DesktopEvent::UseHerdr {
        id,
        generation,
        tab: Tab::Close,
    }));
    assert!(matches!(
        actions[..],
        [Action::Io(IoRequest::HerdrTab {
            tab: Tab::Close,
            ..
        })]
    ));
    // Super+Space while listening cancels the generation; the app does not clear
    // pending entries for that cancel, so the late herdr event must settle it.
    rig.hotkey();
    assert_ne!(rig.generation.current(), generation);
    assert_eq!(
        rig.send(Event::Io(IoEvent::HerdrDone {
            id,
            generation,
            ok: false,
        })),
        [Action::Cancelled {
            id,
            reason: Rejection::Stale,
        }]
    );
    let other = CommandId::next();
    assert_eq!(
        rig.send(Event::Desktop(DesktopEvent::UseHerdr {
            id: other,
            generation,
            tab: Tab::Next,
        })),
        [Action::Cancelled {
            id: other,
            reason: Rejection::Stale,
        }]
    );
}

#[test]
fn browser_labels_are_clicked_through_extension_and_cleared() {
    let labels = [
        label(3, Target::Browser { element: 3 }),
        label(4, Target::Browser { element: 4 }),
    ];
    let mut rig = Rig::new();
    rig.wake();
    let (generation, scan) = scan_of(&rig.say("etiquetas"));
    let id = CommandId::next();
    let actions = rig.send(Event::Io(IoEvent::Scanned {
        id,
        generation,
        scan,
        labels: labels.to_vec(),
        browser: true,
    }));
    // The extension draws these; Dilo keeps its own overlay hidden.
    assert!(shown_labels(&actions).is_none());
    assert!(actions.contains(&Action::Finished {
        id,
        outcome: Outcome::Labels { count: 2 },
    }));
    assert!(actions.contains(&Action::Stt(SttRequest::SetLabels(vec![3, 4]))));

    let click = rig.say("clic tres");
    let (id, generation) = click
        .iter()
        .find_map(|action| match action {
            Action::Io(IoRequest::Activate {
                id,
                generation,
                element: 3,
            }) => Some((*id, *generation)),
            _ => None,
        })
        .expect("activate request");
    assert!(
        !click
            .iter()
            .any(|action| matches!(action, Action::Io(IoRequest::ClearBrowser))),
        "activation clears the extension labels itself"
    );
    let done = rig.send(Event::Io(IoEvent::BrowserActivated {
        id,
        generation,
        ok: true,
    }));
    assert!(done.contains(&Action::Finished {
        id,
        outcome: Outcome::Clicked,
    }));

    // A failed activation is reported and does not click anything else.
    rig.wake();
    let (generation, scan) = scan_of(&rig.say("etiquetas"));
    rig.send(Event::Io(IoEvent::Scanned {
        id: CommandId::next(),
        generation,
        scan,
        labels: labels.to_vec(),
        browser: true,
    }));
    let click = rig.say("clic tres");
    let (id, generation) = click
        .iter()
        .find_map(|action| match action {
            Action::Io(IoRequest::Activate {
                id,
                generation,
                element: 3,
            }) => Some((*id, *generation)),
            _ => None,
        })
        .expect("activate request");
    let failed = rig.send(Event::Io(IoEvent::BrowserActivated {
        id,
        generation,
        ok: false,
    }));
    assert!(failed.contains(&Action::Rejected {
        id,
        reason: Rejection::ClickFailed,
    }));

    // Hiding labels for another command or rejecting them clears the web labels.
    let (generation, scan) = scan_of(&rig.say("etiquetas"));
    rig.send(Event::Io(IoEvent::Scanned {
        id: CommandId::next(),
        generation,
        scan,
        labels: labels.to_vec(),
        browser: true,
    }));
    let actions = rig.say("sube");
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Io(IoRequest::ClearBrowser)))
    );
    let cancel = rig.say("para");
    assert!(cancel.contains(&Action::Io(IoRequest::Cancel)));
}

#[test]
fn browser_empty_scan_falls_back_to_the_grid() {
    let mut rig = Rig::new();
    let area = Rect {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    rig.send(window("Google-chrome", area));
    let (generation, scan) = scan_of(&rig.typed("etiquetas"));
    let actions = rig.send(Event::Io(IoEvent::Scanned {
        id: CommandId::next(),
        generation,
        scan,
        labels: Vec::new(),
        browser: true,
    }));
    let (labels, notice) = shown_labels(&actions).expect("grid shown for unlabelable page");
    assert_eq!(notice, None);
    assert_eq!(labels.len(), 48);
    assert_eq!(labels[0].target, Target::Zoom { level: 1 });
}

#[test]
fn dictation_warms_and_types_only_in_the_original_window() {
    let mut rig = Rig::new();
    rig.wake();
    rig.send(window(
        "Editor",
        Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
    ));
    let actions = rig.say("dictado");
    assert!(actions.contains(&Action::Stt(SttRequest::StartDictation { generation: 0 })));
    assert!(actions.contains(&Action::Io(IoRequest::PrepareDictation { generation: 0 })));
    let actions = rig.transcribed(0, Some("hola"));
    assert_eq!(
        inputs(&actions),
        [Input::TypeInWindow {
            text: Spoken("hola".into()),
            window: Some(42),
        }]
    );
}

#[test]
fn dictation_unavailable_shows_a_notice_and_local_commands_keep_working() {
    for notice in [
        Notice::DictationCap,
        Notice::DictationNoKey,
        Notice::DictationNoNetwork,
    ] {
        let mut rig = Rig::new();
        rig.wake();
        rig.say("dictado");
        assert_eq!(rig.core.state(), State::Dictating);
        let actions = rig.send(Event::Io(IoEvent::DictationUnavailable {
            generation: 0,
            notice,
        }));
        let (labels, shown) = shown_labels(&actions).expect("notice shown");
        assert!(labels.is_empty());
        assert_eq!(shown, Some(notice));
        assert_eq!(rig.core.state(), State::Listening);
        // The old dictation generation can no longer type or show anything.
        assert!(rig.transcribed(0, Some("viejo")).is_empty());
        // Local commands still run.
        let actions = rig.typed("sube");
        assert_eq!(inputs(&actions), [Input::Scroll(dilo::command::Scroll::Up)]);
        assert_eq!(
            rig.say("etiquetas")
                .iter()
                .filter(|action| matches!(action, Action::Io(IoRequest::Scan { .. })))
                .count(),
            1
        );
    }
}

#[test]
fn floating_logo_status_tracks_commands_dictation_and_stop() {
    let mut rig = Rig::new();
    assert_eq!(rig.core.widget_status(), WidgetStatus::Idle);

    let actions = rig.hotkey();
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Io(IoRequest::Status(State::Listening))))
    );
    assert_eq!(rig.core.widget_status(), WidgetStatus::Listening);

    let actions = rig.say("etiquetas");
    assert_eq!(rig.core.widget_status(), WidgetStatus::Working);
    let command_id = actions
        .iter()
        .find_map(|action| match action {
            Action::Parsed { id, kind } if *kind == "labels" => Some(*id),
            _ => None,
        })
        .expect("labels command id");
    let (generation, scan) = scan_of(&actions);
    rig.scanned(generation, scan, &[label(1, Target::Point)]);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Working);
    let now = rig.now;
    rig.send(Event::Desktop(DesktopEvent::Done {
        id: command_id,
        at: now,
    }));
    assert_eq!(rig.core.widget_status(), WidgetStatus::Listening);

    let actions = rig.say("dictado");
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Stt(SttRequest::StartDictation { .. })))
    );
    assert_eq!(rig.core.widget_status(), WidgetStatus::Dictating);
    let generation = rig.generation.current();
    let actions = rig.audio(generation);
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Io(IoRequest::Transcribe { .. })))
    );
    assert_eq!(rig.core.widget_status(), WidgetStatus::Working);
    let actions = rig.transcribed(generation, Some("hola"));
    let done = actions
        .iter()
        .find_map(|action| match action {
            Action::Desktop(DesktopRequest::Perform { id, .. }) => Some(*id),
            _ => None,
        })
        .expect("typing perform id");
    assert_eq!(rig.core.widget_status(), WidgetStatus::Working);
    let now = rig.now;
    rig.send(Event::Desktop(DesktopEvent::Done { id: done, at: now }));
    assert_eq!(rig.core.widget_status(), WidgetStatus::Listening);

    let actions = rig.say("dictado");
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Stt(SttRequest::StartDictation { .. })))
    );
    let generation = rig.generation.current();
    rig.audio(generation);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Working);
    let actions = rig.send(Event::Desktop(DesktopEvent::Stop));
    assert!(actions.contains(&Action::Desktop(DesktopRequest::HideLabels)));
    assert!(actions.contains(&Action::Io(IoRequest::Cancel)));
    assert_eq!(rig.core.state(), State::Idle);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Idle);

    let actions = rig.send(Event::Desktop(DesktopEvent::Stop));
    assert!(actions.contains(&Action::Desktop(DesktopRequest::HideLabels)));
    assert_eq!(rig.core.widget_status(), WidgetStatus::Idle);
}

#[test]
fn window_change_during_a_scan_clears_working_in_idle_and_listening() {
    let mut rig = Rig::new();
    let actions = rig.typed("etiquetas");
    let (generation, scan) = scan_of(&actions);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Working);
    let actions = rig.send(Event::Desktop(DesktopEvent::WindowChanged));
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Cancelled {
            reason: Rejection::Stale,
            ..
        }
    )));
    assert_eq!(rig.core.state(), State::Idle);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Idle);
    assert!(!rig.core.is_working());
    let late = rig.scanned(generation, scan, &[label(1, Target::Point)]);
    assert!(late.is_empty(), "late scan accepted: {late:?}");
    assert_eq!(rig.core.state(), State::Idle);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Idle);

    rig.hotkey();
    assert_eq!(rig.core.widget_status(), WidgetStatus::Listening);
    let actions = rig.say("etiquetas");
    let (generation, scan) = scan_of(&actions);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Working);
    rig.send(Event::Desktop(DesktopEvent::WindowChanged));
    assert_eq!(rig.core.state(), State::Listening);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Listening);
    assert!(!rig.core.is_working());
    let late = rig.scanned(generation, scan, &[label(1, Target::Point)]);
    assert!(late.is_empty(), "late scan accepted: {late:?}");
    assert_eq!(rig.core.state(), State::Listening);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Listening);
}

#[test]
fn listening_timeout_during_a_scan_clears_working() {
    let mut rig = Rig::new();
    rig.hotkey();
    let actions = rig.say("etiquetas");
    let (generation, scan) = scan_of(&actions);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Working);
    let actions = rig.wait(10);
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Io(IoRequest::Status(State::Idle))))
    );
    assert_eq!(rig.core.state(), State::Idle);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Idle);
    assert!(!rig.core.is_working());
    let late = rig.scanned(generation, scan, &[label(1, Target::Point)]);
    assert!(late.is_empty(), "late scan accepted: {late:?}");
    assert_eq!(rig.core.widget_status(), WidgetStatus::Idle);
}

#[test]
fn late_done_from_an_old_command_does_not_clear_a_newer_working_state() {
    let mut rig = Rig::new();
    let old = rig.typed("etiquetas");
    let old_id = old
        .iter()
        .find_map(|action| match action {
            Action::Parsed { id, kind } if *kind == "labels" => Some(*id),
            _ => None,
        })
        .expect("old command id");
    let new = rig.typed("escribe hola");
    let new_id = new
        .iter()
        .find_map(|action| match action {
            Action::Parsed { id, kind } if *kind == "type" => Some(*id),
            _ => None,
        })
        .expect("new command id");
    assert_ne!(old_id, new_id);
    assert_eq!(rig.core.widget_status(), WidgetStatus::Working);
    let now = rig.now;
    rig.send(Event::Desktop(DesktopEvent::Done {
        id: old_id,
        at: now,
    }));
    assert_eq!(
        rig.core.widget_status(),
        WidgetStatus::Working,
        "old Done must not clear the newer command"
    );
    let now = rig.now;
    rig.send(Event::Desktop(DesktopEvent::Done {
        id: new_id,
        at: now,
    }));
    assert_eq!(rig.core.widget_status(), WidgetStatus::Idle);
    assert!(!rig.core.is_working());
}

#[test]
fn input_carries_the_window_the_core_had_seen() {
    let mut rig = Rig::new();
    let target = |actions: &[Action]| {
        actions.iter().find_map(|action| match action {
            Action::Desktop(DesktopRequest::Perform { window, .. }) => Some(*window),
            _ => None,
        })
    };
    assert_eq!(target(&rig.typed("enter")), Some(None));
    let area = Rect {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    rig.send(window("Editor", area));
    assert_eq!(target(&rig.typed("enter")), Some(Some(42)));
    assert_eq!(target(&rig.typed("escribe hola")), Some(Some(42)));
}
