//! The fixed command list and its parser. Pure functions.

use std::collections::BTreeMap;

use crate::{
    messages::Spoken,
    numbers::{self, Number},
};

/// Application aliases (folded, see [`fold`]) and the command line each one starts.
pub type Apps = BTreeMap<String, Vec<String>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Es,
    En,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Tab,
    Escape,
    ArrowUp,
    ArrowDown,
    CtrlC,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Next,
    Previous,
    Close,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Labels,
    Click(Number),
    Type(Spoken),
    Dictation,
    Delete,
    Press(Key),
    Scroll(Scroll),
    /// Holds an alias present in [`Apps`].
    Open(String),
    Tab(Tab),
    Stop,
}

impl Command {
    /// The command type, safe to log.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Labels => "labels",
            Self::Click(_) => "click",
            Self::Type(_) => "type",
            Self::Dictation => "dictation",
            Self::Delete => "delete",
            Self::Press(_) => "key",
            Self::Scroll(_) => "scroll",
            Self::Open(_) => "open",
            Self::Tab(_) => "tab",
            Self::Stop => "stop",
        }
    }

    /// Whether both do the same. Languages differ only in how a number may continue.
    fn same_action(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Click(a), Self::Click(b)) => a.value == b.value,
            (a, b) => a == b,
        }
    }
}

/// Every command without an argument, in both languages, already folded.
pub const FIXED: &[(&str, Command)] = &[
    ("etiquetas", Command::Labels),
    ("labels", Command::Labels),
    ("dictado", Command::Dictation),
    ("dictation", Command::Dictation),
    ("borra", Command::Delete),
    ("delete", Command::Delete),
    ("enter", Command::Press(Key::Enter)),
    ("tab", Command::Press(Key::Tab)),
    ("escape", Command::Press(Key::Escape)),
    ("flecha arriba", Command::Press(Key::ArrowUp)),
    ("arrow up", Command::Press(Key::ArrowUp)),
    ("flecha abajo", Command::Press(Key::ArrowDown)),
    ("arrow down", Command::Press(Key::ArrowDown)),
    ("control c", Command::Press(Key::CtrlC)),
    ("sube", Command::Scroll(Scroll::Up)),
    ("scroll up", Command::Scroll(Scroll::Up)),
    ("baja", Command::Scroll(Scroll::Down)),
    ("scroll down", Command::Scroll(Scroll::Down)),
    ("siguiente pestaña", Command::Tab(Tab::Next)),
    ("next tab", Command::Tab(Tab::Next)),
    ("pestaña anterior", Command::Tab(Tab::Previous)),
    ("previous tab", Command::Tab(Tab::Previous)),
    ("cierra pestaña", Command::Tab(Tab::Close)),
    ("close tab", Command::Tab(Tab::Close)),
    ("para", Command::Stop),
    ("stop", Command::Stop),
];

/// Lowercases, removes vowel accents ("ñ" stays) and collapses spaces.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars().flat_map(char::to_lowercase).map(|c| match c {
            'á' => 'a',
            'é' => 'e',
            'í' => 'i',
            'ó' => 'o',
            'ú' | 'ü' => 'u',
            c => c,
        }));
    }
    out
}

/// Replaces control characters, line breaks included, so typed text cannot press
/// Enter. Returns `None` if nothing is left.
pub fn typable(text: &str) -> Option<Spoken> {
    let clean = text.replace(
        |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'),
        " ",
    );
    let clean = clean.trim();
    (!clean.is_empty()).then(|| Spoken(clean.to_owned()))
}

/// Parses a whole phrase as one command; anything else is `None`.
pub fn parse(phrase: &str, apps: &Apps) -> Option<Command> {
    let phrase = phrase.trim();
    // The text to type is taken verbatim, not folded.
    if let Some((verb, text)) = phrase.split_once(char::is_whitespace)
        && matches!(fold(verb).as_str(), "escribe" | "type")
    {
        return typable(text).map(Command::Type);
    }

    let folded = fold(phrase);
    if let Some((_, command)) = FIXED.iter().find(|(text, _)| *text == folded) {
        return Some(command.clone());
    }
    let (verb, argument) = folded.split_once(' ')?;
    let click = |lang| {
        let words: Vec<&str> = argument.split(' ').collect();
        numbers::parse(&words, lang).map(Command::Click)
    };
    match verb {
        "clic" => click(Lang::Es),
        "click" => click(Lang::En),
        "abre" | "open" => apps
            .contains_key(argument)
            .then(|| Command::Open(argument.to_owned())),
        _ => None,
    }
}

/// What one local model heard.
#[derive(Clone, Debug)]
pub struct Recognition {
    pub text: Spoken,
    /// From 0 to 1.
    pub confidence: f32,
    /// The language of the model.
    pub lang: Lang,
    pub engine: &'static str,
}

/// Which model to believe when both heard a different command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preference {
    /// Language of the command that showed the current labels or grid.
    pub labels: Option<Lang>,
    /// Language of the last unambiguous command, see [`Choice::unambiguous`].
    pub last: Option<Lang>,
    pub primary: Lang,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub command: Command,
    /// The candidate it came from.
    pub index: usize,
    /// Only one candidate matched a command, so its language is the one spoken.
    pub unambiguous: bool,
}

/// Chooses the command among what the models heard.
///
/// Candidates under `min_confidence` are ignored. Above it, confidence is not compared
/// between different commands, because each model has its own scale:
///
/// 1. "Stop" always wins, since cancelling is safe.
/// 2. If only one candidate is a whole command, or all do the same, it runs.
/// 3. Between numbers, the language that showed the labels wins.
/// 4. Otherwise a fixed command beats free text, then the language of the last
///    unambiguous command wins, then the primary one.
pub fn resolve(
    candidates: &[Recognition],
    apps: &Apps,
    min_confidence: f32,
    preference: Preference,
) -> Option<Choice> {
    let mut found: Vec<(Command, usize)> = candidates
        .iter()
        .enumerate()
        // Also false for NaN.
        .filter(|(_, candidate)| candidate.confidence >= min_confidence)
        .filter_map(|(index, candidate)| Some((parse(&candidate.text.0, apps)?, index)))
        .collect();
    let unambiguous = found.len() == 1;
    let is_number = |(command, _): &(Command, usize)| matches!(command, Command::Click(_));
    let is_text = |(command, _): &(Command, usize)| matches!(command, Command::Type(_));

    let position = if let Some(stop) = found.iter().position(|(c, _)| *c == Command::Stop) {
        stop
    } else {
        let numbers = found.iter().all(is_number);
        if !found.iter().all(is_text) {
            found.retain(|item| !is_text(item));
        }
        let (first, _) = found.first()?;
        if found.iter().all(|(command, _)| command.same_action(first)) {
            let confidence = |i: &usize| candidates[found[*i].1].confidence;
            (0..found.len()).max_by(|a, b| confidence(a).total_cmp(&confidence(b)))?
        } else {
            [
                preference.labels.filter(|_| numbers),
                preference.last,
                Some(preference.primary),
            ]
            .into_iter()
            .flatten()
            .find_map(|lang| found.iter().position(|(_, i)| candidates[*i].lang == lang))?
        }
    };
    let (command, index) = found.swap_remove(position);
    Some(Choice {
        command,
        index,
        unambiguous,
    })
}
