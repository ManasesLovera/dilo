//! Measures speech recognition with recorded or synthetic audio.
//!
//! ```bash
//! cargo run --release --example speech -- replay FILE...  # any audio file, real speed
//! cargo run --release --example speech -- commands [RUNS] # synthetic, real speed
//! cargo run --release --example speech -- numbers         # 1 to 99 in both languages
//! cargo run --release --example speech -- wake            # "dilo" and similar phrases
//! ```
//!
//! Synthetic accuracy is not accuracy with a real voice.

use std::{
    error::Error,
    fs,
    path::Path,
    sync::mpsc::{Receiver, Sender, channel},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use dilo::{
    audio::{FRAME_SAMPLES, QUEUE_FRAMES, Writer},
    command::{self, Choice, Command, Lang, Preference, Recognition},
    config::Config,
    core::{Generation, State},
    messages::{Spoken, SttEvent, SttRequest},
    metrics::Stats,
    stt::{
        self, Listener, SAMPLE_RATE,
        vosk::{self, Decoder},
    },
};

#[path = "../tests/common/mod.rs"]
mod common;

type Failure = Box<dyn Error>;

/// From the end of the voice to the result.
const TARGET: Duration = Duration::from_millis(300);

const LABELS: std::ops::RangeInclusive<u32> = 1..=99;

const SPANISH: [(&str, &str); 20] = [
    ("etiquetas", "etiquetas"),
    ("clic siete", "clic siete"),
    ("clic treinta y dos", "clic treinta y dos"),
    ("escribe hola mundo", "escribe hola mundo"),
    ("dictado", "dictado"),
    ("borra", "borra"),
    ("enter", "enter"),
    ("tab", "tab"),
    ("escape", "escape"),
    ("flecha arriba", "flecha arriba"),
    ("flecha abajo", "flecha abajo"),
    ("control c", "control c"),
    ("sube", "sube"),
    ("baja", "baja"),
    ("abre navegador", "abre navegador"),
    ("abre terminal", "abre terminal"),
    ("siguiente pestaña", "siguiente pestaña"),
    ("pestaña anterior", "pestaña anterior"),
    ("cierra pestaña", "cierra pestaña"),
    ("para", "para"),
];

const ENGLISH: [(&str, &str); 20] = [
    ("labels", "labels"),
    ("click seven", "click seven"),
    ("click thirty two", "click thirty two"),
    ("type hello world", "type hello world"),
    ("dictation", "dictation"),
    ("delete", "delete"),
    ("enter", "enter"),
    ("tab", "tab"),
    ("escape", "escape"),
    ("arrow up", "arrow up"),
    ("arrow down", "arrow down"),
    ("control c", "control c"),
    ("scroll up", "scroll up"),
    ("scroll down", "scroll down"),
    ("open chrome", "open chrome"),
    ("open terminal", "open terminal"),
    ("next tab", "next tab"),
    ("previous tab", "previous tab"),
    ("close tab", "close tab"),
    ("stop", "stop"),
];

fn main() -> Result<(), Failure> {
    if let Some(problem) = common::missing() {
        return Err(problem.into());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["replay", files @ ..] if !files.is_empty() => replay(files)?,
        ["commands"] => commands(5)?,
        ["commands", runs] => commands(runs.parse()?)?,
        ["numbers"] => numbers()?,
        ["wake"] => wake()?,
        _ => {
            return Err("usage: speech <replay FILE... | commands [RUNS] | numbers | wake>".into());
        }
    }
    println!("memory: {}", memory()?);
    Ok(())
}

/// The STT thread fed by a fake microphone.
struct Rig {
    writer: Writer,
    requests: Option<Sender<SttRequest>>,
    events: Receiver<SttEvent>,
    thread: Option<JoinHandle<()>>,
}

/// Vosk crashes if the process exits while a model is being freed.
impl Drop for Rig {
    fn drop(&mut self) {
        self.requests = None;
        if let Some(Err(_)) = self.thread.take().map(JoinHandle::join) {
            eprintln!("the STT thread panicked");
        }
    }
}

impl Rig {
    fn new(state: State) -> Result<Self, Failure> {
        let (writer, reader) = common::queue(QUEUE_FRAMES);
        let listener = Listener::new(&Config::default(), Generation::default())?;
        let (requests, receiver) = channel();
        let (sender, events) = channel();
        let thread = thread::spawn(move || {
            let send = |event| {
                let _ = sender.send(event);
            };
            if let Err(error) = stt::run(listener, reader, &receiver, send) {
                eprintln!("{error}");
            }
        });
        requests.send(SttRequest::SetLabels(LABELS.collect()))?;
        requests.send(SttRequest::SetState(state))?;
        Ok(Self {
            writer,
            requests: Some(requests),
            events,
            thread: Some(thread),
        })
    }

    /// Plays a clip between silences and returns when its voice ended and the events.
    fn play(&mut self, clip: &[i16]) -> (Instant, Vec<SttEvent>) {
        let second = SAMPLE_RATE as usize;
        let mut audio = common::room(second * 2 + clip.len());
        for (sample, voice) in audio[second / 2..].iter_mut().zip(clip) {
            *sample = sample.saturating_add(*voice);
        }
        let start = common::replay(&mut self.writer, &audio);
        let voiced = second / 2 + common::voiced_len(clip);
        let end = start + Duration::from_secs(voiced as u64) / SAMPLE_RATE;
        let mut events: Vec<SttEvent> = self.events.try_iter().collect();
        // On a busy computer the result may come after the clip.
        while matches!(
            events.iter().rev().find(|e| is_edge(e)),
            Some(SttEvent::SpeechStarted)
        ) {
            match self.events.recv_timeout(Duration::from_secs(10)) {
                Ok(event) => events.push(event),
                Err(_) => break,
            }
        }
        (end, events)
    }
}

fn is_edge(event: &SttEvent) -> bool {
    matches!(event, SttEvent::SpeechStarted | SttEvent::SpeechEnded)
}

fn choose(candidates: &[Recognition], labels: Option<Lang>) -> Option<Choice> {
    let config = Config::default();
    let preference = Preference {
        labels,
        last: None,
        primary: config.primary_language,
    };
    command::resolve(candidates, &config.apps, config.min_confidence, preference)
}

fn describe(candidates: &[Recognition]) -> String {
    let one = |c: &Recognition| format!("{} {:?} {:.2}", c.engine, c.text.0, c.confidence);
    candidates.iter().map(one).collect::<Vec<_>>().join(", ")
}

fn replay(files: &[&str]) -> Result<(), Failure> {
    let mut rig = Rig::new(State::Listening)?;
    for file in files {
        let (end, events) = rig.play(&common::load(Path::new(file))?);
        println!("{file}:");
        for event in events {
            match event {
                SttEvent::Heard {
                    candidates, times, ..
                } => {
                    let delay = times.stt_done.saturating_duration_since(end);
                    let action = choose(&candidates, None).map(|c| c.command.kind());
                    println!("  heard {} -> {action:?}", describe(&candidates));
                    println!("  {delay:?} after the end of the voice in the file");
                }
                event => println!("  {event:?}"),
            }
        }
    }
    Ok(())
}

fn commands(runs: usize) -> Result<(), Failure> {
    let apps = Config::default().apps;
    let mut rig = Rig::new(State::Listening)?;
    let (mut plain, mut slower) = (Vec::new(), Vec::new());
    let (mut waits, mut decodes) = (Vec::new(), Vec::new());
    for (lang, list) in [(Lang::Es, SPANISH), (Lang::En, ENGLISH)] {
        let (mut correct, mut wrong) = (0, 0);
        for (spoken, expected) in list {
            let clip = common::synth(spoken, lang, 175)?;
            let expected = command::parse(expected, &apps).ok_or("bad test phrase")?;
            for run in 0..runs {
                let (end, events) = rig.play(&clip);
                let mut result = None;
                for event in events {
                    if let SttEvent::Heard {
                        candidates, times, ..
                    } = event
                    {
                        let delay = times.stt_done.saturating_duration_since(end);
                        // Text waits longer by design.
                        if matches!(expected, Command::Type(_)) {
                            slower.push(delay);
                        } else {
                            plain.push(delay);
                            waits.push(times.silence_confirmed.saturating_duration_since(end));
                            decodes.push(times.stt_done - times.silence_confirmed);
                            if delay > TARGET {
                                println!("  {spoken:?} took {delay:?}, waiting {:?}", waits.last());
                            }
                        }
                        result = Some(candidates);
                    }
                }
                let candidates = result.unwrap_or_default();
                let chosen = choose(&candidates, Some(lang)).map(|c| c.command);
                match &chosen {
                    Some(c) if same(c, &expected) => correct += 1,
                    chosen => {
                        wrong += usize::from(chosen.is_some());
                        if run == 0 {
                            println!("  {spoken:?} -> {chosen:?}: {}", describe(&candidates));
                        }
                    }
                }
            }
        }
        println!(
            "{lang:?}: {correct} of {} correct, {wrong} wrong commands",
            list.len() * runs
        );
    }
    println!("end of voice to result: {:?}", Stats::of(plain));
    println!("  until the silence was confirmed: {:?}", Stats::of(waits));
    println!("  decoding after that: {:?}", Stats::of(decodes));
    println!("same for text to type: {:?}", Stats::of(slower));
    Ok(())
}

fn same(a: &Command, b: &Command) -> bool {
    match (a, b) {
        (Command::Click(a), Command::Click(b)) => a.value == b.value,
        (a, b) => a == b,
    }
}

/// The method of M0: whole clips plus 160 ms of silence, without voice detection.
fn numbers() -> Result<(), Failure> {
    let config = Config::default();
    let labels: Vec<u32> = LABELS.collect();
    let decoders = [Lang::Es, Lang::En].map(|lang| {
        let decoder = Decoder::start(lang, &vosk::model_dir(lang).ok_or("no HOME")?)?;
        let phrases = vosk::grammar(lang, &config.apps, &labels, State::Listening, true);
        decoder.set_grammar(phrases)?;
        Ok::<_, Failure>(decoder)
    });
    let [es, en] = decoders;
    let decoders = [es?, en?];
    for (lang, verb) in [(Lang::Es, "clic"), (Lang::En, "click")] {
        let (mut own, mut correct, mut blocked, mut wrong) = (0, 0, 0, 0);
        for number in LABELS {
            let mut clip = common::synth(&format!("{verb} {number}"), lang, 175)?;
            clip.resize(clip.len() + FRAME_SAMPLES * 8, 0);
            let mut candidates = Vec::new();
            let pending = decoders
                .each_ref()
                .map(|decoder| decoder.decode(&clip, false));
            for (words, decoder) in pending.into_iter().zip(&decoders) {
                let (text, confidence) = vosk::join(&words?.wait()?);
                candidates.push(Recognition {
                    text: Spoken(text),
                    confidence,
                    lang: decoder.lang(),
                    engine: vosk::engine(decoder.lang()),
                });
            }
            let is_right = |c: Option<Choice>| {
                matches!(c?.command, Command::Click(n) if n.value == number).then_some(())
            };
            let alone = &candidates[usize::from(lang == Lang::En)..][..1];
            own += usize::from(is_right(choose(alone, None)).is_some());
            let chosen = choose(&candidates, Some(lang));
            if is_right(chosen.clone()).is_some() {
                correct += 1;
                continue;
            }
            match chosen {
                Some(_) => wrong += 1,
                None => blocked += 1,
            }
            println!("  {number}: {}", describe(&candidates));
        }
        println!(
            "{lang:?}: right for its own model {own}, correct {correct}, blocked {blocked}, wrong {wrong}"
        );
    }
    Ok(())
}

fn wake() -> Result<(), Failure> {
    let mut rig = Rig::new(State::Idle)?;
    for wake in ["hey dilo", "dilo"] {
        for (lang, phrases) in [(Lang::Es, &SPANISH[..]), (Lang::En, &ENGLISH[..])] {
            for speed in [130, 175] {
                for pause in [" ", ", "] {
                    let (mut woke, mut correct) = (0, 0);
                    for (phrase, _) in phrases {
                        // The name of the program is a Spanish word in both languages.
                        let mut clip =
                            common::synth(&format!("{wake}{pause}{phrase}"), Lang::Es, speed)?;
                        if lang == Lang::En {
                            clip = common::synth(wake, Lang::Es, speed)?;
                            clip.truncate(common::voiced_len(&clip));
                            if pause == ", " {
                                clip.resize(clip.len() + SAMPLE_RATE as usize / 10, 0);
                            }
                            clip.extend(common::synth(phrase, lang, speed)?);
                        }
                        let (_, events) = rig.play(&clip);
                        let apps = Config::default().apps;
                        let expected = command::parse(phrase, &apps).ok_or("bad test phrase")?;
                        for event in events {
                            match event {
                                SttEvent::Wake => woke += 1,
                                SttEvent::Heard { candidates, .. } => {
                                    let chosen = choose(&candidates, Some(lang)).map(|c| c.command);
                                    if chosen.is_some_and(|c| same(&c, &expected)) {
                                        correct += 1;
                                    } else {
                                        println!("  {phrase:?}: {}", describe(&candidates));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    println!(
                        "{lang:?}, wake {wake:?}, speed {speed}, pause {pause:?}: woke {woke}, correct {correct}, of {}",
                        phrases.len()
                    );
                }
            }
        }
    }
    let unrelated = [
        "digo",
        "digo etiquetas",
        "digo que sí",
        "el hilo",
        "hola mundo",
        "dímelo mañana",
        "el filo del cuchillo",
        "vamos a comer",
        "kilo y medio",
        "dile que venga",
        "buenos días",
        "la película empieza ahora",
    ];
    for speed in [130, 175] {
        for phrase in unrelated {
            let (_, events) = rig.play(&common::synth(phrase, Lang::Es, speed)?);
            if events.iter().any(|event| matches!(event, SttEvent::Wake)) {
                println!("false wake at speed {speed}: {phrase:?}");
            }
        }
    }
    Ok(())
}

/// Resident memory now and at its peak.
fn memory() -> Result<String, Failure> {
    let status = fs::read_to_string("/proc/self/status")?;
    let lines = status
        .lines()
        .filter(|line| line.starts_with("VmRSS") || line.starts_with("VmHWM"));
    let text: Vec<&str> = lines.flat_map(str::split_whitespace).collect();
    Ok(text.join(" "))
}
