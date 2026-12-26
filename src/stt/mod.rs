//! The speech engine interface and the listener that turns audio into commands.

pub mod openrouter;
pub mod vosk;

use std::{
    collections::VecDeque,
    error::Error,
    fmt,
    future::Future,
    pin::Pin,
    sync::mpsc::{Receiver, TryRecvError},
    time::{Duration, Instant},
};

use self::vosk::{Decoder, WAKE, Word};
use crate::{
    audio::{FRAME_SAMPLES, FRAME_TIME, Frame, Reader, Samples, Status},
    command::{self, Apps, Command, Lang, Recognition},
    config::Config,
    core::{Generation, State},
    messages::{Audio, SpeechTimes, Spoken, SttEvent, SttRequest},
    metrics::CommandId,
    vad::Vad,
};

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
    /// Network engines: time from starting the request to the response arriving.
    pub first_byte: Option<Duration>,
    /// Network engines: time from starting the request to the complete body.
    pub response_done: Option<Duration>,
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

/// Silence both models hear before they are asked for a result; without it the last
/// sounds of a phrase are lost.
const TRAILING_SILENCE: Duration = Duration::from_millis(160);
/// Silence that ends a phrase that may go on, such as "clic treinta" ("y dos").
const UNFINISHED_SILENCE: Duration = Duration::from_millis(300);
/// Silence that ends a text to type.
const TEXT_SILENCE: Duration = Duration::from_millis(500);
/// Longer silence that ends a cloud dictation utterance.
const DICTATION_SILENCE: Duration = Duration::from_millis(500);
/// Frames with voice in a row that start a phrase, so clicks and knocks do not.
const ONSET: usize = 2;
/// Frames kept from before the voice was noticed: 300 ms.
const LEAD_IN: usize = 15;
/// A longer phrase is cut, for example with music.
const LONGEST_PHRASE: Duration = Duration::from_secs(15);
/// Time without audio after which the microphone counts as lost.
const LOST: Duration = Duration::from_millis(300);
/// How far after the detected voice onset the wake phrase may start. Anything later
/// was not the first words after silence.
const WAKE_START_MARGIN: usize = SAMPLE_RATE as usize / 8;
/// Voiced audio allowed after a bare wake word; more means the phrase was longer and
/// the rest went unrecognized.
const WAKE_TRAILING_MARGIN: usize = SAMPLE_RATE as usize / 10;
/// Longest gap between "hey" and "dilo" inside the wake phrase. A longer gap is a
/// separate word stream such as "tengo un hilo".
const WAKE_WORD_GAP: usize = SAMPLE_RATE as usize * 60 / 1000;

/// Turns microphone audio into recognized commands. It runs on the STT thread.
pub struct Listener {
    es: Decoder,
    en: Decoder,
    vad: Vad,
    generation: Generation,
    apps: Apps,
    min_confidence: f32,
    end_silence: Duration,
    wake_word: bool,
    state: State,
    labels: Vec<u32>,
    stream: u64,
    lead_in: VecDeque<Samples>,
    /// Frames with voice in a row.
    onset: usize,
    phrase: Option<Phrase>,
}

/// Speech in progress.
struct Phrase {
    generation: u64,
    /// Everything the models heard, to decode parts of it again.
    audio: Vec<i16>,
    speech_end: Instant,
    silence: Duration,
    /// Sample where the detected voice starts, after the lead-in.
    voice_start: usize,
    /// Sample after the last voiced frame.
    voiced_end: usize,
    /// What it says, once there was enough silence. More voice makes it obsolete.
    heard: Option<Heard>,
}

struct Heard {
    /// The wake word came first. It is not in the words below.
    wake: bool,
    es: Vec<Word>,
    en: Vec<Word>,
    /// Sample where the command starts, after the wake words when present.
    command_start: usize,
    /// The silence that ends the phrase, given these words.
    needed: Duration,
    /// During dictation, `para` or `stop` said alone (language, word, confidence).
    dictation_stop: Option<(Lang, String, f32)>,
}

impl Listener {
    /// Loads both models, which takes about a second.
    pub fn new(config: &Config, generation: Generation) -> Result<Self, SttError> {
        let start = |lang| {
            let dir = vosk::model_dir(lang).ok_or_else(|| SttError("HOME is not set".into()))?;
            Decoder::start(lang, &dir)
        };
        let mut listener = Self {
            es: start(Lang::Es)?,
            en: start(Lang::En)?,
            vad: Vad::default(),
            generation,
            apps: config.apps.clone(),
            min_confidence: config.min_confidence,
            end_silence: config.end_silence,
            wake_word: config.wake_word,
            state: State::Idle,
            labels: Vec::new(),
            stream: 0,
            lead_in: VecDeque::with_capacity(LEAD_IN),
            onset: 0,
            phrase: None,
        };
        listener.update_grammar()?;
        // Answers once loaded.
        listener.es.finish()?.wait()?;
        listener.en.finish()?.wait()?;
        Ok(listener)
    }

    /// Applies a request from the core.
    pub fn request(&mut self, request: SttRequest) -> Result<Vec<SttEvent>, SttError> {
        match request {
            SttRequest::SetState(state) if state != self.state => {
                let leaving_dictation = self.state == State::Dictating;
                self.state = state;
                let mut events = Vec::new();
                if leaving_dictation {
                    // Drop any unfinished dictation utterance so it cannot later be
                    // heard as a command, and release the core's speaking flag.
                    events = self.interrupt()?;
                }
                self.update_grammar()?;
                return Ok(events);
            }
            SttRequest::SetLabels(labels) if labels != self.labels => {
                self.labels = labels;
                self.update_grammar()?;
            }
            SttRequest::SetState(_) | SttRequest::SetLabels(_) => {}
            SttRequest::StartDictation { generation: _ } => {
                self.lead_in.clear();
                self.onset = 0;
            }
        }
        Ok(Vec::new())
    }

    /// Handles the next 20 ms. `device` names the microphone when the stream changes.
    pub fn push(
        &mut self,
        frame: &Frame,
        device: impl FnOnce() -> String,
    ) -> Result<Vec<SttEvent>, SttError> {
        let mut events = Vec::new();
        if frame.stream != self.stream {
            events = self.interrupt()?;
            self.stream = frame.stream;
            self.vad.switch(&device());
        }
        let voice = self.vad.is_voice(&frame.samples);
        let Some(phrase) = &mut self.phrase else {
            if self.state == State::Idle && !self.wake_word {
                // Only the hotkey activates listening; do not run Vosk on idle speech.
                self.lead_in.clear();
                self.onset = 0;
                return Ok(events);
            }
            if self.lead_in.len() == LEAD_IN {
                self.lead_in.pop_front();
            }
            self.lead_in.push_back(frame.samples);
            self.onset = if voice { self.onset + 1 } else { 0 };
            if self.onset >= ONSET {
                self.onset = 0;
                let voice_start = self.lead_in.len().saturating_sub(ONSET) * FRAME_SAMPLES;
                let mut audio = Vec::with_capacity(SAMPLE_RATE as usize * 4);
                for samples in &self.lead_in {
                    audio.extend_from_slice(samples);
                    feed(&self.es, &self.en, self.state, self.wake_word, samples)?;
                }
                self.lead_in.clear();
                let voiced_end = audio.len();
                self.phrase = Some(Phrase {
                    generation: self.generation.current(),
                    audio,
                    speech_end: frame.end,
                    silence: Duration::ZERO,
                    voice_start,
                    voiced_end,
                    heard: None,
                });
                events.push(SttEvent::SpeechStarted);
            }
            return Ok(events);
        };

        phrase.audio.extend_from_slice(&frame.samples);
        if voice {
            phrase.speech_end = frame.end;
            phrase.silence = Duration::ZERO;
            phrase.voiced_end = phrase.audio.len();
        } else {
            phrase.silence += FRAME_TIME;
        }
        if voice && phrase.heard.take().is_some() {
            // It went on after all, so the models need it from the start.
            feed_all(
                &self.es,
                &self.en,
                self.state,
                self.wake_word,
                &phrase.audio,
            )?;
        } else if phrase.heard.is_none() {
            feed(
                &self.es,
                &self.en,
                self.state,
                self.wake_word,
                &frame.samples,
            )?;
        }

        let longest = LONGEST_PHRASE.as_secs() as usize * SAMPLE_RATE as usize;
        let too_long = phrase.audio.len() >= longest;
        let silence = phrase.silence;
        if silence < self.end_silence && !too_long {
            return Ok(events);
        }
        if let Some(mut phrase) = self.phrase.take() {
            let heard = match phrase.heard.take() {
                Some(heard) => heard,
                None => self.hear(&phrase)?,
            };
            if silence >= heard.needed || too_long {
                self.finish(phrase, heard, &mut events)?;
                events.push(SttEvent::SpeechEnded);
            } else {
                phrase.heard = Some(heard);
                self.phrase = Some(phrase);
            }
        }
        Ok(events)
    }

    /// Discards the phrase in progress because its audio was cut.
    pub fn interrupt(&mut self) -> Result<Vec<SttEvent>, SttError> {
        self.lead_in.clear();
        self.onset = 0;
        let mut events = Vec::new();
        if self.phrase.take().is_some() {
            self.es.restart()?;
            self.en.restart()?;
            events.push(SttEvent::SpeechEnded);
        }
        if self.state == State::Dictating {
            events.push(SttEvent::DictationFailed {
                generation: self.generation.current(),
            });
        }
        Ok(events)
    }

    /// Changes what the models listen for. Speech in progress is heard again.
    fn update_grammar(&mut self) -> Result<(), SttError> {
        for decoder in [&self.es, &self.en] {
            let phrases = vosk::grammar(
                decoder.lang(),
                &self.apps,
                &self.labels,
                self.state,
                self.wake_word,
            );
            decoder.set_grammar(phrases)?;
        }
        if let Some(phrase) = &mut self.phrase {
            phrase.heard = None;
            feed_all(
                &self.es,
                &self.en,
                self.state,
                self.wake_word,
                &phrase.audio,
            )?;
        }
        Ok(())
    }

    /// The wake phrase `dilo` or `hey dilo` at the start of `words`, when whole and
    /// confident. Near-homophones such as "digo" may still false-wake synthetically;
    /// this is a documented residual risk pending live-voice testing.
    fn wake_words(&self, words: &[Word]) -> Option<usize> {
        match words {
            [hey, dilo, ..] if hey.text == "hey" && dilo.text == WAKE => {
                let confidence = (hey.confidence + dilo.confidence) * 0.5;
                (confidence >= self.min_confidence).then_some(2)
            }
            [dilo, ..] if dilo.text == WAKE => {
                (dilo.confidence >= self.min_confidence).then_some(1)
            }
            _ => None,
        }
    }

    /// Asks both models what the phrase says. That also makes them ready for the next.
    fn hear(&self, phrase: &Phrase) -> Result<Heard, SttError> {
        let mut silence = phrase.silence;
        while silence < TRAILING_SILENCE {
            feed(
                &self.es,
                &self.en,
                self.state,
                self.wake_word,
                &[0; FRAME_SAMPLES],
            )?;
            silence += FRAME_TIME;
        }
        let (es, en) = (self.es.finish()?, self.en.finish()?);
        let mut heard = Heard {
            wake: false,
            es: es.wait()?,
            en: en.wait()?,
            command_start: 0,
            needed: Duration::ZERO,
            dictation_stop: None,
        };
        if self.wake_word
            && let Some(wake_len) = self.wake_words(&heard.es)
        {
            let wake_start = heard.es[0].start;
            let wake_end = heard.es[wake_len - 1].end.min(phrase.audio.len());
            let rest = &heard.es[wake_len..];
            let rest_text = vosk::join(rest);
            let free_text = rest
                .first()
                .is_some_and(|word| word.text == vosk::text_verb(Lang::Es));
            let rest_ok = rest.is_empty()
                || ((free_text || rest_text.1 >= self.min_confidence)
                    && command::parse(&rest_text.0, &self.apps).is_some());
            // The wake phrase must be the first thing said after silence, its two
            // words must be close together, and a bare wake phrase must not have
            // unheard speech after it.
            let first_ok = wake_start <= phrase.voice_start + WAKE_START_MARGIN;
            let close =
                heard.es[wake_len - 1].start <= heard.es[0].end.saturating_add(WAKE_WORD_GAP);
            let bare_ok = !rest.is_empty() || phrase.voiced_end <= wake_end + WAKE_TRAILING_MARGIN;
            if first_ok && close && rest_ok && bare_ok {
                heard.wake = true;
                heard.command_start = wake_end;
                heard.es.drain(..wake_len);
                // The English model does not know the wake word, so it must not hear
                // it. While idle it only knows [unk], so there is nothing to decode.
                heard.en = match heard.es.is_empty() || self.state == State::Idle {
                    true => Vec::new(),
                    false => {
                        let command = &phrase.audio[wake_end..];
                        self.en.decode(command, false)?.wait()?
                    }
                };
            }
        }
        if self.state == State::Dictating {
            heard.dictation_stop = self.dictation_stop(phrase, &heard);
            heard.needed = if heard.dictation_stop.is_some() {
                Duration::ZERO
            } else {
                DICTATION_SILENCE
            };
            return Ok(heard);
        }
        heard.needed = self.silence_needed(&heard);
        Ok(heard)
    }

    /// Finds `para` or `stop` only when it spans the whole voiced utterance; the
    /// same word inside a sentence is text and is sent to the cloud.
    fn dictation_stop(&self, phrase: &Phrase, heard: &Heard) -> Option<(Lang, String, f32)> {
        let candidates = [(Lang::Es, "para", &heard.es), (Lang::En, "stop", &heard.en)];
        // Allowed slack at either end of the word for Vosk's word timing.
        let margin = SAMPLE_RATE as usize * 180 / 1000;
        for (lang, expected, words) in candidates {
            let real: Vec<&Word> = words
                .iter()
                .filter(|word| !word.text.is_empty() && word.text != "[unk]")
                .collect();
            if real.len() != 1 {
                continue;
            }
            let word = real[0];
            if word.text != expected || word.confidence < self.min_confidence {
                continue;
            }
            let starts_ok = word.start <= phrase.voice_start.saturating_add(margin);
            let ends_ok = word.end.saturating_add(margin) >= phrase.voiced_end;
            if !starts_ok || !ends_ok {
                continue;
            }
            // Confirm with an unrestricted pass that there are no other words.
            let decoder = match lang {
                Lang::Es => &self.es,
                Lang::En => &self.en,
            };
            let free = decoder.decode(&phrase.audio, true).ok()?.wait().ok()?;
            let free_words: Vec<&str> = free
                .iter()
                .map(|word| word.text.as_str())
                .filter(|text| !text.is_empty() && *text != "[unk]")
                .collect();
            if free_words == [expected] {
                return Some((lang, expected.to_owned(), word.confidence));
            }
        }
        None
    }

    /// How long to wait for more speech after these words.
    fn silence_needed(&self, heard: &Heard) -> Duration {
        if self.state == State::Idle && !heard.wake {
            return Duration::ZERO;
        }
        if self.state == State::Idle && heard.es.is_empty() && heard.en.is_empty() {
            return Duration::ZERO;
        }
        let (mut whole, mut number, mut text) = (false, false, false);
        for (words, lang) in [(&heard.es, Lang::Es), (&heard.en, Lang::En)] {
            let (phrase, confidence) = vosk::join(words);
            if words.len() > 1 && words[0].text == vosk::text_verb(lang) {
                text = true;
            } else if confidence >= self.min_confidence
                && let Some(command) = command::parse(&phrase, &self.apps)
            {
                match command {
                    Command::Click(n) if n.may_continue_to(&self.labels) => number = true,
                    _ => whole = true,
                }
            }
        }
        match (number, whole, text) {
            (true, ..) => UNFINISHED_SILENCE,
            // A fixed command wins over text anyway.
            (_, true, _) => Duration::ZERO,
            (_, _, true) => TEXT_SILENCE,
            // Perhaps only the start of a command.
            _ => UNFINISHED_SILENCE,
        }
    }

    /// Reports a phrase that ended.
    fn finish(
        &self,
        phrase: Phrase,
        heard: Heard,
        events: &mut Vec<SttEvent>,
    ) -> Result<(), SttError> {
        let silence_confirmed = Instant::now();
        if self.state == State::Dictating {
            if let Some((lang, text, confidence)) = heard.dictation_stop {
                events.push(SttEvent::Heard {
                    id: CommandId::next(),
                    generation: phrase.generation,
                    candidates: vec![Recognition {
                        text: Spoken(text),
                        confidence,
                        lang,
                        engine: vosk::engine(lang),
                    }],
                    times: SpeechTimes {
                        speech_end: phrase.speech_end,
                        silence_confirmed,
                        stt_done: Instant::now(),
                    },
                });
            } else if self.generation.is_current(phrase.generation) {
                let end = phrase.voiced_end.min(phrase.audio.len()).max(1);
                events.push(SttEvent::DictationAudio {
                    id: CommandId::next(),
                    generation: phrase.generation,
                    audio: Audio(phrase.audio[..end].to_vec()),
                    times: SpeechTimes {
                        speech_end: phrase.speech_end,
                        silence_confirmed,
                        stt_done: Instant::now(),
                    },
                });
            }
            return Ok(());
        }
        if heard.wake {
            // A cancel changes the generation, so a wake word heard before it
            // must not reactivate listening or run its joined command.
            if !self.generation.is_current(phrase.generation) {
                return Ok(());
            }
            events.push(SttEvent::Wake);
        } else if self.state == State::Idle {
            return Ok(());
        }
        let mut candidates = Vec::new();
        let start = if heard.wake { heard.command_start } else { 0 };
        for (decoder, words, start) in [(&self.es, heard.es, start), (&self.en, heard.en, start)] {
            let lang = decoder.lang();
            let (mut text, mut confidence) = vosk::join(&words);
            // The grammar cannot hold free text: hear the phrase again without it. The
            // whole phrase, because cutting it after the verb loses the next word.
            if let Some(verb) = words.first()
                && verb.text == vosk::text_verb(lang)
            {
                let free = decoder.decode(&phrase.audio[start..], true)?.wait()?;
                let (rest, rest_confidence) = vosk::join(free.get(1..).unwrap_or_default());
                text = format!("{} {rest}", verb.text);
                confidence = verb.confidence.min(rest_confidence);
            }
            if !words.is_empty() {
                candidates.push(Recognition {
                    text: Spoken(text),
                    confidence,
                    lang,
                    engine: vosk::engine(lang),
                });
            }
        }
        if !candidates.is_empty() {
            events.push(SttEvent::Heard {
                id: CommandId::next(),
                generation: phrase.generation,
                candidates,
                times: SpeechTimes {
                    speech_end: phrase.speech_end,
                    silence_confirmed,
                    stt_done: Instant::now(),
                },
            });
        }
        Ok(())
    }
}

/// Sends audio to the models that need it: while idle, only Spanish has the wake word.
/// With the wake word off, idle feeds nothing.
fn feed(
    es: &Decoder,
    en: &Decoder,
    state: State,
    wake_word: bool,
    samples: &Samples,
) -> Result<(), SttError> {
    if state != State::Idle {
        es.feed(samples)?;
        en.feed(samples)?;
    } else if wake_word {
        es.feed(samples)?;
    }
    Ok(())
}

fn feed_all(
    es: &Decoder,
    en: &Decoder,
    state: State,
    wake_word: bool,
    audio: &[i16],
) -> Result<(), SttError> {
    let (frames, _) = audio.as_chunks();
    frames
        .iter()
        .try_for_each(|samples| feed(es, en, state, wake_word, samples))
}

/// The STT thread: listens until `requests` closes or a model fails. `events` must not
/// block.
pub fn run(
    mut listener: Listener,
    mut audio: Reader,
    requests: &Receiver<SttRequest>,
    mut events: impl FnMut(SttEvent),
) -> Result<(), SttError> {
    loop {
        loop {
            match requests.try_recv() {
                Ok(request) => listener.request(request)?.into_iter().for_each(&mut events),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        let heard = match audio.recv(LOST) {
            Some(frame) => listener.push(&frame, || match audio.status() {
                Status::Capturing(device) | Status::Failed(device, _) => device.id,
                Status::Waiting => String::new(),
            })?,
            None => listener.interrupt()?,
        };
        heard.into_iter().for_each(&mut events);
    }
}
