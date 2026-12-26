//! Commands, wake word and local free text.
//!
//! Each language has a [`Decoder`]: a thread that owns one Vosk model, so both languages
//! decode the same audio at the same time. Commands use a restricted grammar.

use std::{
    env,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel},
    thread::{self, JoinHandle},
    time::Instant,
};

use vosk::{DecodingState, LogLevel, Model, Recognizer};

use super::{SAMPLE_RATE, SpeechEngine, SttError, Transcript, Transcription};
use crate::{
    audio::Samples,
    command::{Apps, Lang},
    core::State,
    messages::Spoken,
};

/// The wake word. It is not in the English model's vocabulary.
pub const WAKE: &str = "dilo";
/// The two-word wake phrase accepted while idle alongside bare `dilo`.
pub const HEY_WAKE: &str = "hey dilo";
/// Wake phrases accepted while idle: `dilo` and `hey dilo`.
pub const WAKE_FORMS: [&str; 2] = [HEY_WAKE, WAKE];

/// Stands for any speech outside the grammar.
const UNKNOWN: &str = "[unk]";

/// Jobs waiting for a decoder. If it falls behind, the STT thread waits here and the
/// audio queue drops frames.
const JOBS: usize = 64;

const SPANISH: &[&str] = &[
    "etiquetas",
    "dictado",
    "borra",
    "enter",
    "tab",
    "escape",
    "flecha arriba",
    "flecha abajo",
    "control c",
    "sube",
    "baja",
    "siguiente pestaña",
    "pestaña anterior",
    "cierra pestaña",
    "para",
];

const ENGLISH: &[&str] = &[
    "labels",
    "dictation",
    "delete",
    "enter",
    "tab",
    "escape",
    "arrow up",
    "arrow down",
    "control c",
    "scroll up",
    "scroll down",
    "next tab",
    "previous tab",
    "close tab",
    "stop",
];

/// The phrases one model listens for. `labels` are the numbers on screen.
///
/// Every command also appears joined to each wake form, because "dilo" and "hey dilo" as
/// separate phrases were lost in continuous speech. With `wake_word` off, idle hears
/// nothing.
pub fn grammar(
    lang: Lang,
    apps: &Apps,
    labels: &[u32],
    state: State,
    wake_word: bool,
) -> Vec<String> {
    let (fixed, click, open) = match lang {
        Lang::Es => (SPANISH, "clic", "abre"),
        Lang::En => (ENGLISH, "click", "open"),
    };
    let mut phrases = vec![UNKNOWN.to_owned()];
    if state == State::Dictating {
        phrases.extend(fixed.last().map(|&stop| stop.to_owned()));
        return phrases;
    }
    let mut commands: Vec<String> = fixed.iter().map(|&phrase| phrase.to_owned()).collect();
    commands.push(format!("{} {UNKNOWN}", text_verb(lang)));
    commands.extend(apps.keys().map(|alias| format!("{open} {alias}")));
    for &label in labels {
        let forms = number_words(label, lang);
        commands.extend(forms.into_iter().map(|words| format!("{click} {words}")));
    }
    if lang == Lang::Es && wake_word {
        for wake in WAKE_FORMS {
            phrases.push(wake.to_owned());
            phrases.extend(commands.iter().map(|command| format!("{wake} {command}")));
        }
    }
    // While idle only the wake word matters. The English model is used after it.
    if lang == Lang::En || state == State::Listening {
        phrases.extend(commands);
    }
    phrases
}

/// The word before a text to type.
pub fn text_verb(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => "escribe",
        Lang::En => "type",
    }
}

/// How a number from 0 to 999 is said, spelled as in the models. Empty above that.
fn number_words(number: u32, lang: Lang) -> Vec<String> {
    const ES: [&str; 30] = [
        "cero",
        "uno",
        "dos",
        "tres",
        "cuatro",
        "cinco",
        "seis",
        "siete",
        "ocho",
        "nueve",
        "diez",
        "once",
        "doce",
        "trece",
        "catorce",
        "quince",
        "dieciséis",
        "diecisiete",
        "dieciocho",
        "diecinueve",
        "veinte",
        "veintiuno",
        "veintidós",
        "veintitrés",
        "veinticuatro",
        "veinticinco",
        "veintiséis",
        "veintisiete",
        "veintiocho",
        "veintinueve",
    ];
    const ES_TENS: [&str; 7] = [
        "treinta",
        "cuarenta",
        "cincuenta",
        "sesenta",
        "setenta",
        "ochenta",
        "noventa",
    ];
    const ES_HUNDREDS: [&str; 9] = [
        "ciento",
        "doscientos",
        "trescientos",
        "cuatrocientos",
        "quinientos",
        "seiscientos",
        "setecientos",
        "ochocientos",
        "novecientos",
    ];
    const EN: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const EN_TENS: [&str; 8] = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let n = number as usize;
    let below_100 = |n: usize| match (lang, n) {
        (Lang::Es, 0..30) => ES[n].to_owned(),
        (Lang::Es, _) if n.is_multiple_of(10) => ES_TENS[n / 10 - 3].to_owned(),
        (Lang::Es, _) => format!("{} y {}", ES_TENS[n / 10 - 3], ES[n % 10]),
        (Lang::En, 0..20) => EN[n].to_owned(),
        (Lang::En, _) if n.is_multiple_of(10) => EN_TENS[n / 10 - 2].to_owned(),
        (Lang::En, _) => format!("{} {}", EN_TENS[n / 10 - 2], EN[n % 10]),
    };
    match (lang, n / 100, n % 100) {
        (_, 0, rest) => vec![below_100(rest)],
        (_, 10.., _) => Vec::new(),
        (Lang::Es, 1, 0) => vec!["cien".to_owned()],
        (Lang::Es, hundreds, 0) => vec![ES_HUNDREDS[hundreds - 1].to_owned()],
        (Lang::Es, hundreds, rest) => {
            vec![format!("{} {}", ES_HUNDREDS[hundreds - 1], below_100(rest))]
        }
        (Lang::En, hundreds, 0) => vec![format!("{} hundred", EN[hundreds])],
        (Lang::En, hundreds, rest) => vec![
            format!("{} hundred {}", EN[hundreds], below_100(rest)),
            format!("{} hundred and {}", EN[hundreds], below_100(rest)),
        ],
    }
}

/// Where the installation steps put the model of a language.
pub fn model_dir(lang: Lang) -> Option<PathBuf> {
    let name = match lang {
        Lang::Es => "vosk-model-small-es-0.42",
        Lang::En => "vosk-model-small-en-us-0.15",
    };
    let base = PathBuf::from(env::var_os("HOME")?).join(".local/share/dilo");
    Some(base.join(name).join(name))
}

/// A recognized word. It has no `Debug`, so spoken text cannot reach a log.
#[derive(Clone)]
pub struct Word {
    pub text: String,
    /// From 0 to 1.
    pub confidence: f32,
    /// Sample where the word starts, from the start of the phrase.
    pub start: usize,
    /// Sample where the word ends, from the start of the phrase.
    pub end: usize,
}

/// The text of some words and their average confidence, 0 without words.
pub fn join(words: &[Word]) -> (String, f32) {
    let text: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
    let sum: f32 = words.iter().map(|word| word.confidence).sum();
    (text.join(" "), sum / words.len().max(1) as f32)
}

enum Job {
    Grammar(Vec<String>),
    Restart,
    Audio(Box<Samples>),
    Finish(Sender<Vec<Word>>),
    Decode {
        audio: Vec<i16>,
        free: bool,
        reply: Sender<Vec<Word>>,
    },
    Stop,
}

/// One Vosk model on its own thread.
pub struct Decoder {
    lang: Lang,
    jobs: SyncSender<Job>,
    thread: Option<JoinHandle<()>>,
}

impl Decoder {
    /// Starts loading a model, which takes about a second. Errors in the model show up
    /// in the first call that returns something.
    pub fn start(lang: Lang, model: &Path) -> Result<Self, SttError> {
        if !model.join("am/final.mdl").is_file() {
            return Err(SttError(format!("no Vosk model in {}", model.display())));
        }
        // Vosk would log words of the grammar, such as application names.
        vosk::set_log_level(LogLevel::Error);
        let path = model.display().to_string();
        let (jobs, queue) = sync_channel(JOBS);
        let thread = thread::Builder::new()
            .name(engine(lang).into())
            .spawn(move || {
                // Ending the thread closes the channels, which reports the failure.
                Model::new(path).and_then(|model| work(model, &queue));
            })
            .map_err(|error| SttError(format!("cannot start a speech thread: {error}")))?;
        Ok(Self {
            lang,
            jobs,
            thread: Some(thread),
        })
    }

    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// Replaces the grammar and discards the phrase in progress. Phrases with words the
    /// model does not know are left out.
    pub fn set_grammar(&self, phrases: Vec<String>) -> Result<(), SttError> {
        self.send(Job::Grammar(phrases))
    }

    /// Discards the phrase in progress.
    pub fn restart(&self) -> Result<(), SttError> {
        self.send(Job::Restart)
    }

    pub fn feed(&self, samples: &Samples) -> Result<(), SttError> {
        self.send(Job::Audio(Box::new(*samples)))
    }

    /// Ends the phrase and starts a new one.
    pub fn finish(&self) -> Result<Pending<Vec<Word>>, SttError> {
        self.ask(Job::Finish)
    }

    /// Decodes a whole phrase, without touching the one in progress. `free` allows any
    /// text instead of the grammar.
    pub fn decode(&self, audio: &[i16], free: bool) -> Result<Pending<Vec<Word>>, SttError> {
        let audio = audio.to_vec();
        self.ask(|reply| Job::Decode { audio, free, reply })
    }

    fn ask<T>(&self, job: impl FnOnce(Sender<T>) -> Job) -> Result<Pending<T>, SttError> {
        let (reply, answer) = channel();
        self.send(job(reply))?;
        Ok(Pending {
            answer,
            lang: self.lang,
        })
    }

    fn send(&self, job: Job) -> Result<(), SttError> {
        self.jobs.send(job).map_err(|_| stopped(self.lang))
    }
}

/// Waits for the thread, because Vosk crashes if the process exits while it frees a model.
impl Drop for Decoder {
    fn drop(&mut self) {
        // Both fail only if the thread has already ended.
        let _ = self.jobs.send(Job::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// An answer being prepared by a [`Decoder`].
pub struct Pending<T> {
    answer: Receiver<T>,
    lang: Lang,
}

impl<T> Pending<T> {
    pub fn wait(self) -> Result<T, SttError> {
        self.answer.recv().map_err(|_| stopped(self.lang))
    }
}

fn stopped(lang: Lang) -> SttError {
    SttError(format!("{} failed or could not load", engine(lang)))
}

pub fn engine(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => "vosk-es",
        Lang::En => "vosk-en",
    }
}

/// Free text in the language of the model.
impl SpeechEngine for Decoder {
    fn name(&self) -> &'static str {
        engine(self.lang)
    }

    fn transcribe<'a>(&'a mut self, audio: &'a [i16]) -> Transcription<'a> {
        Box::pin(async move {
            let start = Instant::now();
            let words = self.decode(audio, true)?.wait()?;
            let (text, confidence) = join(&words);
            Ok(Transcript {
                text: Spoken(text),
                confidence: (!words.is_empty()).then_some(confidence),
                engine: self.name(),
                elapsed: start.elapsed(),
                first_byte: None,
                response_done: None,
            })
        })
    }
}

/// Serves jobs until the [`Decoder`] is dropped. `None` if Vosk fails.
fn work(mut model: Model, queue: &Receiver<Job>) -> Option<()> {
    let mut phrases = vec![UNKNOWN.to_owned()];
    // Vosk 0.3.1 sets the grammar only when creating a recognizer. That takes about a
    // millisecond, so a new one is made ready after every phrase.
    let mut phrase = Phrase::new(&model, Some(&phrases))?;
    for job in queue {
        // A failed reply means nobody waits for it any more.
        match job {
            Job::Grammar(wanted) => {
                phrases = wanted
                    .iter()
                    .filter_map(|phrase| spell(&mut model, phrase))
                    .collect();
                phrase = Phrase::new(&model, Some(&phrases))?;
            }
            Job::Stop => break,
            Job::Restart => phrase = Phrase::new(&model, Some(&phrases))?,
            Job::Audio(samples) => phrase.feed(&samples[..])?,
            Job::Finish(reply) => {
                let _ = reply.send(phrase.finish());
                phrase = Phrase::new(&model, Some(&phrases))?;
            }
            Job::Decode { audio, free, reply } => {
                let mut whole = Phrase::new(&model, (!free).then_some(&phrases))?;
                whole.feed(&audio)?;
                let _ = reply.send(whole.finish());
            }
        }
    }
    Some(())
}

/// Spells a phrase with words of the model, or `None` if one is missing. Application
/// names have lost their accents, so a word may need one back ("musica").
fn spell(model: &mut Model, phrase: &str) -> Option<String> {
    let words: Option<Vec<String>> = phrase
        .split(' ')
        .map(|word| {
            if model.find_word(word).is_some() {
                return Some(word.to_owned());
            }
            word.char_indices().find_map(|(at, vowel)| {
                let accented = match vowel {
                    'a' => "á",
                    'e' => "é",
                    'i' => "í",
                    'o' => "ó",
                    'u' => "ú",
                    _ => return None,
                };
                let word = format!("{}{accented}{}", &word[..at], &word[at + 1..]);
                model.find_word(&word).is_some().then_some(word)
            })
        })
        .collect();
    Some(words?.join(" "))
}

/// The recognition of one phrase.
struct Phrase {
    recognizer: Recognizer,
    /// Words from before a pause that Vosk took for the end of the phrase.
    words: Vec<Word>,
}

impl Phrase {
    fn new(model: &Model, grammar: Option<&Vec<String>>) -> Option<Self> {
        let rate = SAMPLE_RATE as f32;
        let mut recognizer = match grammar {
            Some(phrases) => Recognizer::new_with_grammar(model, rate, phrases)?,
            None => Recognizer::new(model, rate)?,
        };
        recognizer.set_words(true);
        Some(Self {
            recognizer,
            words: Vec::new(),
        })
    }

    fn feed(&mut self, samples: &[i16]) -> Option<()> {
        match self.recognizer.accept_waveform(samples).ok()? {
            DecodingState::Running => Some(()),
            DecodingState::Finalized => {
                let words = words(self.recognizer.result());
                self.words.extend(words);
                Some(())
            }
            DecodingState::Failed => None,
        }
    }

    fn finish(mut self) -> Vec<Word> {
        self.words.extend(words(self.recognizer.final_result()));
        self.words
    }
}

fn words(result: vosk::CompleteResult) -> Vec<Word> {
    let words = result.single().map(|single| single.result);
    words
        .unwrap_or_default()
        .iter()
        .map(|word| Word {
            text: word.word.to_owned(),
            confidence: word.conf,
            start: (word.start.max(0.0) * SAMPLE_RATE as f32) as usize,
            end: (word.end.max(0.0) * SAMPLE_RATE as f32) as usize,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        command::{self, Command, FIXED, fold},
        config::Config,
    };

    #[test]
    fn the_grammars_have_every_command_and_nothing_else() {
        let apps = Config::default().apps;
        let labels: Vec<u32> = (0..=999).collect();
        let es = grammar(Lang::Es, &apps, &labels, State::Listening, true);
        let en = grammar(Lang::En, &apps, &labels, State::Listening, true);
        for (phrase, _) in FIXED {
            assert!(es.iter().chain(&en).any(|p| p == phrase), "{phrase}");
        }
        for alias in apps.keys() {
            assert!(es.contains(&format!("abre {alias}")), "{alias}");
            assert!(en.contains(&format!("open {alias}")), "{alias}");
            for wake in WAKE_FORMS {
                assert!(es.contains(&format!("{wake} abre {alias}")), "{alias}");
            }
        }
        for phrase in es.iter().chain(&en) {
            let command = WAKE_FORMS
                .iter()
                .find_map(|wake| phrase.strip_prefix(&format!("{wake} ")))
                .unwrap_or(phrase);
            if command != UNKNOWN && !WAKE_FORMS.contains(&phrase.as_str()) {
                assert!(command::parse(command, &apps).is_some(), "{phrase}");
            }
        }
    }

    #[test]
    fn numbers_are_spelled_as_they_are_parsed() {
        let apps = Apps::new();
        for number in 0..=999 {
            for (lang, verb) in [(Lang::Es, "clic"), (Lang::En, "click")] {
                let forms = number_words(number, lang);
                assert!(!forms.is_empty(), "{number}");
                for words in forms {
                    match command::parse(&format!("{verb} {words}"), &apps) {
                        Some(Command::Click(parsed)) => assert_eq!(parsed.value, number),
                        _ => panic!("{words}"),
                    }
                }
            }
        }
        assert!(number_words(1000, Lang::Es).is_empty());
    }

    #[test]
    fn the_grammar_follows_the_state_and_the_labels() {
        let apps = Config::default().apps;
        let has = |lang, labels: &[u32], state, wake_word: bool, phrase: &str| {
            grammar(lang, &apps, labels, state, wake_word)
                .iter()
                .any(|p| fold(p) == phrase)
        };
        assert!(has(Lang::Es, &[7], State::Listening, true, "clic siete"));
        assert!(has(
            Lang::Es,
            &[7],
            State::Listening,
            true,
            "hey dilo clic siete"
        ));
        assert!(has(
            Lang::Es,
            &[7],
            State::Listening,
            true,
            "dilo clic siete"
        ));
        assert!(!has(Lang::Es, &[7], State::Listening, true, "clic ocho"));
        // Idle hears commands only after a wake phrase.
        assert!(!has(Lang::Es, &[7], State::Idle, true, "clic siete"));
        assert!(has(Lang::Es, &[7], State::Idle, true, "dilo clic siete"));
        assert!(has(Lang::Es, &[7], State::Idle, true, "dilo"));
        assert!(has(
            Lang::Es,
            &[7],
            State::Idle,
            true,
            "hey dilo clic siete"
        ));
        assert!(has(Lang::Es, &[7], State::Idle, true, "hey dilo"));
        // With the wake word off, idle hears nothing and commands still work
        // after the hotkey.
        assert_eq!(
            grammar(Lang::Es, &apps, &[7], State::Idle, false),
            [UNKNOWN]
        );
        assert!(!has(
            Lang::Es,
            &[7],
            State::Listening,
            false,
            "dilo clic siete"
        ));
        assert!(!has(
            Lang::Es,
            &[7],
            State::Listening,
            false,
            "hey dilo clic siete"
        ));
        assert!(has(Lang::Es, &[7], State::Listening, false, "clic siete"));
        for (lang, stop) in [(Lang::Es, "para"), (Lang::En, "stop")] {
            assert_eq!(
                grammar(lang, &apps, &[7], State::Dictating, true),
                [UNKNOWN, stop]
            );
        }
    }
}
