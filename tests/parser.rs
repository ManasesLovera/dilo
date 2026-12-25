use dilo::{
    command::{Command, Key, Lang, Recognition, Scroll, Tab, fold, parse, resolve},
    config::Config,
    messages::Spoken,
    numbers::{self, Number},
};

fn click(value: u32, continuation: Option<(u32, u32)>) -> Command {
    Command::Click(Number {
        value,
        continuation: continuation.map(|(a, b)| a..=b),
    })
}

#[test]
fn valid_commands() {
    use Command::{Delete, Dictation, Labels, Open, Press, Stop};
    let table = [
        ("etiquetas", Labels),
        ("labels", Labels),
        ("  Etiquetas  ", Labels),
        ("dictado", Dictation),
        ("dictation", Dictation),
        ("borra", Delete),
        ("delete", Delete),
        ("enter", Press(Key::Enter)),
        ("tab", Press(Key::Tab)),
        ("escape", Press(Key::Escape)),
        ("flecha arriba", Press(Key::ArrowUp)),
        ("arrow up", Press(Key::ArrowUp)),
        ("flecha abajo", Press(Key::ArrowDown)),
        ("arrow down", Press(Key::ArrowDown)),
        ("control c", Press(Key::CtrlC)),
        ("sube", Command::Scroll(Scroll::Up)),
        ("scroll up", Command::Scroll(Scroll::Up)),
        ("baja", Command::Scroll(Scroll::Down)),
        ("scroll   down", Command::Scroll(Scroll::Down)),
        ("siguiente pestaña", Command::Tab(Tab::Next)),
        ("next tab", Command::Tab(Tab::Next)),
        ("pestaña anterior", Command::Tab(Tab::Previous)),
        ("previous tab", Command::Tab(Tab::Previous)),
        ("cierra pestaña", Command::Tab(Tab::Close)),
        ("close tab", Command::Tab(Tab::Close)),
        ("para", Stop),
        ("stop", Stop),
        ("clic siete", click(7, None)),
        ("click seven", click(7, Some((700, 799)))),
        ("clic 32", click(32, None)),
        ("click 32", click(32, None)),
        ("clic treinta", click(30, Some((31, 39)))),
        ("clic treinta y dos", click(32, None)),
        ("click thirty two", click(32, None)),
        ("abre navegador", Open("navegador".into())),
        ("open terminal", Open("terminal".into())),
        (
            "escribe Hola, Señor",
            Command::Type(Spoken("Hola, Señor".into())),
        ),
        (
            "type  two  spaces",
            Command::Type(Spoken("two  spaces".into())),
        ),
        ("escribe para", Command::Type(Spoken("para".into()))),
        ("type a\nb\r\n", Command::Type(Spoken("a b".into()))),
    ];
    let apps = Config::default().apps;
    for (phrase, expected) in table {
        assert_eq!(parse(phrase, &apps), Some(expected), "{phrase:?}");
    }
}

#[test]
fn invalid_phrases() {
    let table = [
        "",
        "   ",
        // Partial or padded commands.
        "clic",
        "click",
        "escribe",
        "type   ",
        "abre",
        "open",
        "flecha",
        "etiquetas por favor",
        "por favor para",
        "para ya",
        "stop it",
        "cierra",
        "close the tab",
        "clic siete ahora",
        "clic 7.",
        // Mixed languages inside one command.
        "clic seven",
        "click siete",
        "siguiente tab",
        // Unknown words and applications.
        "dilo etiquetas",
        "abre la puerta",
        "open herdr",
        // Bad numbers.
        "clic treinta y",
        "clic treinta dos",
        "clic veinte y uno",
        "clic ciento",
        "clic mil",
        "click a",
        "click twenty zero",
        "click one twenty",
        "click one hundred and",
        "clic 1000",
        "clic -1",
        "clic 007",
    ];
    let apps = Config::default().apps;
    for phrase in table {
        assert_eq!(parse(phrase, &apps), None, "{phrase:?}");
    }
}

/// Language, words, value and the range the number may continue into.
type Row = (Lang, &'static str, u32, Option<(u32, u32)>);

#[test]
fn numbers_and_whether_they_may_continue() {
    use Lang::{En, Es};
    let table: &[Row] = &[
        (Es, "cero", 0, None),
        (Es, "uno", 1, None),
        (Es, "dos", 2, None),
        (Es, "dieciséis", 16, None),
        (Es, "veinte", 20, None),
        (Es, "veintidós", 22, None),
        (Es, "treinta", 30, Some((31, 39))),
        (Es, "noventa y nueve", 99, None),
        (Es, "cien", 100, None),
        (Es, "ciento cinco", 105, None),
        (Es, "ciento treinta", 130, Some((131, 139))),
        (Es, "doscientos", 200, Some((201, 299))),
        (Es, "novecientos noventa y nueve", 999, None),
        (Es, "45", 45, None),
        (En, "zero", 0, None),
        (En, "one", 1, Some((100, 199))),
        (En, "nine", 9, Some((900, 999))),
        (En, "thirteen", 13, None),
        (En, "thirty", 30, Some((31, 39))),
        (En, "twenty-one", 21, None),
        (En, "a hundred", 100, Some((101, 199))),
        (En, "one hundred and five", 105, None),
        (En, "two hundred forty", 240, Some((241, 249))),
        (En, "nine hundred ninety nine", 999, None),
        (En, "999", 999, None),
    ];
    for &(lang, text, value, continuation) in table {
        let folded = fold(text);
        let words: Vec<&str> = folded.split(' ').collect();
        let expected = Number {
            value,
            continuation: continuation.map(|(a, b)| a..=b),
        };
        assert_eq!(numbers::parse(&words, lang), Some(expected), "{text:?}");
    }
}

#[test]
fn waits_only_when_a_longer_label_is_on_screen() {
    let thirty = numbers::parse(&["treinta"], Lang::Es).unwrap();
    assert!(thirty.may_continue_to(&[30, 32]));
    assert!(!thirty.may_continue_to(&[3, 30, 40]));
    let seven = numbers::parse(&["siete"], Lang::Es).unwrap();
    assert!(!seven.may_continue_to(&[7, 70, 700]));
}

#[test]
fn ambiguity_between_the_two_models() {
    let heard = |text: &str, confidence| Recognition {
        text: Spoken(text.into()),
        confidence,
        engine: "test",
    };
    // Spanish result, English result, expected command and the index it came from.
    let table = [
        // Only one model matched a command.
        (("etiquetas", 0.9), ("the", 1.0), Some((Command::Labels, 0))),
        (("de", 1.0), ("labels", 0.7), Some((Command::Labels, 1))),
        // Both agree; the surer one is taken.
        (
            ("tab", 0.7),
            ("tab", 0.9),
            Some((Command::Press(Key::Tab), 1)),
        ),
        (
            ("clic siete", 0.9),
            ("click seven", 0.8),
            Some((click(7, None), 0)),
        ),
        // Different commands never run, whatever the confidence.
        (
            ("clic treinta y dos", 0.7),
            ("click twenty four", 1.0),
            None,
        ),
        (("sube", 1.0), ("scroll down", 0.6), None),
        // Stop is safe, so it wins.
        (("para", 0.7), ("tab", 1.0), Some((Command::Stop, 0))),
        // Below the floor or not a number: ignored.
        (
            ("sube", 0.5),
            ("scroll down", 0.6),
            Some((Command::Scroll(Scroll::Down), 1)),
        ),
        (("sube", f32::NAN), ("", 1.0), None),
        (("para", 0.2), ("", 1.0), None),
    ];
    let apps = Config::default().apps;
    for ((es, es_confidence), (en, en_confidence), expected) in table {
        let candidates = [heard(es, es_confidence), heard(en, en_confidence)];
        assert_eq!(
            resolve(&candidates, &apps, 0.6),
            expected,
            "{es:?} / {en:?}"
        );
    }
}
