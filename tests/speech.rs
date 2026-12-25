//! Tests with the real models and synthetic speech. They are skipped, with a message, if
//! the models, espeak-ng or ffmpeg are missing.

use std::{
    sync::mpsc::channel,
    thread,
    time::{Duration, Instant},
};

use dilo::{
    audio::{FRAME_SAMPLES, FRAME_TIME, Frame},
    command::{self, Command, Lang, Preference},
    config::Config,
    core::{Generation, State},
    messages::{SttEvent, SttRequest},
    stt::{self, Listener, SpeechEngine, vosk},
    vad::Vad,
};

mod common;

/// A listener fed as fast as it can decode.
struct Rig {
    listener: Listener,
    stream: u64,
    now: Instant,
}

impl Rig {
    fn new(state: State) -> Option<Self> {
        if let Some(problem) = common::missing() {
            eprintln!("SKIPPED: {problem}");
            return None;
        }
        let mut listener = Listener::new(&Config::default(), Generation::default()).unwrap();
        let labels = (1..=40).collect();
        listener.request(SttRequest::SetLabels(labels)).unwrap();
        listener.request(SttRequest::SetState(state)).unwrap();
        Some(Self {
            listener,
            stream: 1,
            now: Instant::now(),
        })
    }

    fn feed(&mut self, audio: &[i16]) -> Vec<SttEvent> {
        let mut events = Vec::new();
        for chunk in audio.chunks(FRAME_SAMPLES) {
            let mut samples = [0; FRAME_SAMPLES];
            samples[..chunk.len()].copy_from_slice(chunk);
            self.now += FRAME_TIME;
            let frame = Frame {
                stream: self.stream,
                end: self.now,
                samples,
            };
            events.extend(self.listener.push(&frame, || "fake".into()).unwrap());
        }
        events
    }

    fn say(&mut self, text: &str, lang: Lang) -> Vec<SttEvent> {
        let clip = common::synth(text, lang, 175).unwrap();
        self.feed(&[common::room(8000), clip, common::room(12000)].concat())
    }
}

fn commands(events: &[SttEvent], lang: Lang) -> Vec<Command> {
    let config = Config::default();
    let preference = Preference {
        labels: Some(lang),
        last: Some(lang),
        primary: lang,
    };
    events
        .iter()
        .filter_map(|event| match event {
            SttEvent::Heard { candidates, .. } => {
                command::resolve(candidates, &config.apps, 0.6, preference)
            }
            _ => None,
        })
        .map(|choice| choice.command)
        .collect()
}

fn click(phrase: &str) -> Command {
    command::parse(phrase, &Config::default().apps).unwrap()
}

#[test]
fn commands_in_both_languages() {
    let Some(mut rig) = Rig::new(State::Listening) else {
        return;
    };
    for (phrase, lang) in [
        ("etiquetas", Lang::Es),
        ("clic siete", Lang::Es),
        ("abre navegador", Lang::Es),
        ("labels", Lang::En),
        ("click thirty two", Lang::En),
        ("scroll down", Lang::En),
    ] {
        let events = rig.say(phrase, lang);
        assert_eq!(commands(&events, lang), [click(phrase)], "{phrase}");
        assert!(matches!(events[0], SttEvent::SpeechStarted));
        assert!(matches!(events.last(), Some(SttEvent::SpeechEnded)));
    }
}

#[test]
fn idle_needs_the_wake_word() {
    let Some(mut rig) = Rig::new(State::Idle) else {
        return;
    };
    let events = rig.say("etiquetas", Lang::Es);
    assert!(
        matches!(events[..], [SttEvent::SpeechStarted, SttEvent::SpeechEnded]),
        "{events:?}"
    );
    let events = rig.say("dilo etiquetas", Lang::Es);
    assert!(matches!(events[1], SttEvent::Wake), "{events:?}");
    assert_eq!(commands(&events, Lang::Es), [Command::Labels]);
}

#[test]
fn a_pause_inside_a_number_does_not_end_it() {
    let Some(mut rig) = Rig::new(State::Listening) else {
        return;
    };
    let mut first = common::synth("click thirty", Lang::En, 175).unwrap();
    first.truncate(common::voiced_len(&first));
    let second = common::synth("two", Lang::En, 175).unwrap();
    // About 200 ms with the silence before "two": longer than what ends a command.
    let pause = common::room(2400);
    let audio = [
        common::room(8000),
        first,
        pause,
        second,
        common::room(12000),
    ]
    .concat();
    let both = rig.feed(&audio);
    assert_eq!(commands(&both, Lang::En), [click("click thirty two")]);

    // Without a longer number on screen there is nothing to wait for.
    rig.listener
        .request(SttRequest::SetLabels(vec![2, 30]))
        .unwrap();
    let events = rig.feed(&audio);
    assert_eq!(commands(&events, Lang::En)[0], click("click thirty"));
}

#[test]
fn a_grammar_change_during_speech_keeps_the_phrase() {
    let Some(mut rig) = Rig::new(State::Idle) else {
        return;
    };
    let clip = common::synth("flecha arriba", Lang::Es, 175).unwrap();
    let (start, end) = clip.split_at(clip.len() / 2);
    rig.feed(&[&common::room(8000), start].concat());
    // The hotkey was pressed while speaking.
    rig.listener
        .request(SttRequest::SetState(State::Listening))
        .unwrap();
    let events = rig.feed(&[end, &common::room(12000)].concat());
    assert_eq!(commands(&events, Lang::Es), [click("flecha arriba")]);
}

#[test]
fn a_lost_or_switched_microphone_ends_the_speech() {
    let Some(mut rig) = Rig::new(State::Listening) else {
        return;
    };
    let clip = common::synth("siguiente pestaña", Lang::Es, 175).unwrap();
    let half = [&common::room(8000), &clip[..clip.len() / 2]].concat();
    assert_eq!(rig.feed(&half).len(), 1);
    rig.stream = 2;
    let events = rig.feed(&common::room(FRAME_SAMPLES));
    assert!(matches!(events[..], [SttEvent::SpeechEnded]), "{events:?}");
    // The half phrase must not leak into the next one.
    let events = rig.say("sube", Lang::Es);
    assert_eq!(commands(&events, Lang::Es), [click("sube")]);

    // The same through the STT thread, when the audio just stops.
    let (mut writer, reader) = common::queue(1000);
    let (requests, receiver) = channel();
    let (sender, events) = channel();
    let thread = thread::spawn(move || {
        stt::run(rig.listener, reader, &receiver, |event| {
            sender.send(event).unwrap();
        })
    });
    writer.write(&half);
    let wait = Duration::from_secs(20);
    assert!(matches!(
        events.recv_timeout(wait),
        Ok(SttEvent::SpeechStarted)
    ));
    assert!(matches!(
        events.recv_timeout(wait),
        Ok(SttEvent::SpeechEnded)
    ));
    drop(requests);
    thread.join().unwrap().unwrap();
}

#[test]
fn free_text() {
    let Some(mut rig) = Rig::new(State::Listening) else {
        return;
    };
    let events = rig.say("escribe buenos días", Lang::Es);
    assert_eq!(commands(&events, Lang::Es), [click("escribe buenos días")]);

    let model = vosk::model_dir(Lang::En).unwrap();
    let mut engine = vosk::Decoder::start(Lang::En, &model).unwrap();
    let clip = common::synth("see you tomorrow", Lang::En, 175).unwrap();
    let clip = [common::room(4800), clip, common::room(4800)].concat();
    let mut work = engine.transcribe(&clip);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let std::task::Poll::Ready(result) = work.as_mut().poll(&mut context) else {
        panic!("local engines finish when polled");
    };
    assert_eq!(result.unwrap().text.0, "see you tomorrow");
}

#[test]
fn a_missing_model_is_an_error() {
    let error = vosk::Decoder::start(Lang::Es, "/nonexistent".as_ref()).err();
    assert!(error.unwrap().0.contains("/nonexistent"));
}

#[test]
fn the_noise_level_is_learned_for_each_microphone() {
    let mut vad = Vad::default();
    let noise = |loudness: i16| {
        let mut frame = [0; FRAME_SAMPLES];
        for (sample, noise) in frame.iter_mut().zip(common::room(FRAME_SAMPLES)) {
            *sample = noise * loudness;
        }
        frame
    };
    vad.switch("loud");
    let voices = (0..200).filter(|_| vad.is_voice(&noise(30))).count();
    let loud = vad.noise();
    vad.switch("quiet");
    (0..200).for_each(|_| {
        vad.is_voice(&noise(1));
    });
    let quiet = vad.noise();
    assert!(voices < 10, "{voices} frames of noise taken for voice");
    assert!(loud > quiet + 20.0, "loud {loud}, quiet {quiet}");
    // Going back does not start from zero.
    vad.switch("loud");
    assert_eq!(vad.noise(), loud);
}
