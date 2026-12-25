//! Spanish and English spoken numbers, and digits, to integers from 0 to 999.

use std::ops::RangeInclusive;

use crate::command::Lang;

/// The largest number understood.
pub const MAX: u32 = 999;

/// A recognized number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Number {
    pub value: u32,
    /// The numbers that saying more words could still produce: after "treinta",
    /// 31 to 39 ("treinta y dos"). `None` when the number is complete.
    pub continuation: Option<RangeInclusive<u32>>,
}

impl Number {
    /// Whether a longer number on screen could still be what the user is saying.
    pub fn may_continue_to(&self, labels: &[u32]) -> bool {
        self.continuation
            .as_ref()
            .is_some_and(|range| labels.iter().any(|label| range.contains(label)))
    }
}

const SPANISH_SMALL: [&str; 30] = [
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
    "dieciseis",
    "diecisiete",
    "dieciocho",
    "diecinueve",
    "veinte",
    "veintiuno",
    "veintidos",
    "veintitres",
    "veinticuatro",
    "veinticinco",
    "veintiseis",
    "veintisiete",
    "veintiocho",
    "veintinueve",
];

/// From 30.
const SPANISH_TENS: [&str; 7] = [
    "treinta",
    "cuarenta",
    "cincuenta",
    "sesenta",
    "setenta",
    "ochenta",
    "noventa",
];

/// From 200.
const SPANISH_HUNDREDS: [&str; 8] = [
    "doscientos",
    "trescientos",
    "cuatrocientos",
    "quinientos",
    "seiscientos",
    "setecientos",
    "ochocientos",
    "novecientos",
];

const ENGLISH_SMALL: [&str; 20] = [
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

/// From 20.
const ENGLISH_TENS: [&str; 8] = [
    "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

/// Parses all of `words` as one number. Words must be lowercase and without accents,
/// as [`fold`](crate::command::fold) returns them.
pub fn parse(words: &[&str], lang: Lang) -> Option<Number> {
    if let [word] = words
        && word.bytes().all(|b| b.is_ascii_digit())
    {
        // A leading zero is more likely a mistake than a label.
        if word.len() > 1 && word.starts_with('0') {
            return None;
        }
        let value = word.parse().ok().filter(|value| *value <= MAX)?;
        return Some(complete(value));
    }
    match lang {
        Lang::Es => spanish(words),
        Lang::En => {
            let words: Vec<&str> = words.iter().flat_map(|w| w.split('-')).collect();
            english(&words)
        }
    }
}

fn complete(value: u32) -> Number {
    Number {
        value,
        continuation: None,
    }
}

fn continuing(value: u32, more: u32) -> Number {
    Number {
        value,
        continuation: Some(value + 1..=value + more),
    }
}

fn offset(number: Number, by: u32) -> Number {
    Number {
        value: number.value + by,
        continuation: number
            .continuation
            .map(|range| range.start() + by..=range.end() + by),
    }
}

fn position(table: &[&str], word: &str) -> Option<u32> {
    table.iter().position(|w| *w == word).map(|i| i as u32)
}

fn unit(table: &[&str], word: &str) -> Option<u32> {
    position(table, word).filter(|n| (1..=9).contains(n))
}

fn spanish(words: &[&str]) -> Option<Number> {
    let (first, rest) = words.split_first()?;
    let hundreds = match *first {
        "cien" => return rest.is_empty().then(|| complete(100)),
        // "ciento" is never a number by itself.
        "ciento" => return spanish_below_100(rest).map(|n| offset(n, 100)),
        word => position(&SPANISH_HUNDREDS, word).map(|i| (i + 2) * 100),
    };
    match hundreds {
        Some(value) if rest.is_empty() => Some(continuing(value, 99)),
        Some(value) => spanish_below_100(rest).map(|n| offset(n, value)),
        None => spanish_below_100(words),
    }
}

/// From 1 to 99, plus "cero" when it is the only word.
fn spanish_below_100(words: &[&str]) -> Option<Number> {
    match words {
        [word] => match position(&SPANISH_TENS, word) {
            Some(i) => Some(continuing((i + 3) * 10, 9)),
            None => position(&SPANISH_SMALL, word).map(complete),
        },
        [tens, "y", last] => {
            let tens = (position(&SPANISH_TENS, tens)? + 3) * 10;
            Some(complete(tens + unit(&SPANISH_SMALL, last)?))
        }
        _ => None,
    }
}

fn english(words: &[&str]) -> Option<Number> {
    if let [head, "hundred", rest @ ..] = words {
        let hundreds = match *head {
            "a" => 100,
            word => unit(&ENGLISH_SMALL, word)? * 100,
        };
        let rest = match rest {
            [] => return Some(continuing(hundreds, 99)),
            ["and", rest @ ..] => rest,
            rest => rest,
        };
        // "one hundred zero" is not a number.
        return english_below_100(rest)
            .filter(|n| n.value > 0)
            .map(|n| offset(n, hundreds));
    }
    let number = english_below_100(words)?;
    // "two" can still become "two hundred ...".
    if words.len() == 1 && (1..=9).contains(&number.value) {
        return Some(Number {
            continuation: Some(number.value * 100..=number.value * 100 + 99),
            ..number
        });
    }
    Some(number)
}

fn english_below_100(words: &[&str]) -> Option<Number> {
    match words {
        [word] => match position(&ENGLISH_TENS, word) {
            Some(i) => Some(continuing((i + 2) * 10, 9)),
            None => position(&ENGLISH_SMALL, word).map(complete),
        },
        [tens, last] => {
            let tens = (position(&ENGLISH_TENS, tens)? + 2) * 10;
            Some(complete(tens + unit(&ENGLISH_SMALL, last)?))
        }
        _ => None,
    }
}
