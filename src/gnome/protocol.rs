//! Names, wire types and conversions of the D-Bus contract. Pure functions.

use std::time::Duration;

use crate::{
    command::{Key, Lang, Scroll},
    config::Chord,
    labels::{Label, Rect, Surface},
    messages::ActiveWindowInfo,
    widget::WidgetStatus,
};

use super::EXTENSION_UUID;

/// The only protocol version Dilo speaks.
pub(crate) const VERSION: u32 = 1;

pub(crate) const DILO_NAME: &str = "com.manaseslovera.Dilo";
pub(crate) const EXTENSION_NAME: &str = "com.manaseslovera.Dilo.Shell";
pub(crate) const EXTENSION_PATH: &str = "/com/manaseslovera/Dilo/Shell";
pub(crate) const EXTENSION_INTERFACE: &str = "com.manaseslovera.Dilo.Shell1";
pub(crate) const GNOME_SHELL_NAME: &str = "org.gnome.Shell";
const ERROR_PREFIX: &str = "com.manaseslovera.Dilo.Error.";

/// The most labels in one `ShowOverlay`.
const MAX_LABELS: usize = 1000;
/// The most characters in one `TypeText`.
const MAX_TEXT: usize = 4096;

pub(crate) const SHIFT: u32 = 1;
pub(crate) const CONTROL: u32 = 2;
pub(crate) const ALT: u32 = 4;
pub(crate) const SUPER: u32 = 8;

/// x, y, width, height.
pub(crate) type WireRect = (i32, i32, i32, i32);

/// WINDOW: id, pid, app_id, client_type, frame, buffer, client_scale, monitor_scale,
/// monitor.
pub(crate) type WireWindow = (u64, u32, String, u32, WireRect, WireRect, f64, f64, i32);

/// Number, x, y, width, height.
pub(crate) type WireLabel = (u32, i32, i32, i32, i32);

fn rect((x, y, width, height): WireRect) -> Rect {
    Rect {
        x,
        y,
        width: u32::try_from(width).unwrap_or(0),
        height: u32::try_from(height).unwrap_or(0),
    }
}

pub(crate) fn window_info(window: WireWindow) -> ActiveWindowInfo {
    let (id, pid, app_id, _client_type, frame, buffer, client_scale, _monitor_scale, _monitor) =
        window;
    let scale = if client_scale.is_finite() && client_scale > 0.0 {
        client_scale
    } else {
        1.0
    };
    ActiveWindowInfo {
        pid,
        class: app_id,
        geometry: rect(frame),
        window: id,
        surface: Some(Surface {
            buffer: rect(buffer),
            scale,
        }),
    }
}

/// What the core is told when the extension is gone.
pub(crate) fn no_window(monitor: Rect) -> ActiveWindowInfo {
    ActiveWindowInfo {
        pid: 0,
        class: String::new(),
        geometry: monitor,
        window: 0,
        surface: None,
    }
}

pub(crate) fn wire_labels(labels: &[Label]) -> Vec<WireLabel> {
    let size = |size: u32| i32::try_from(size).unwrap_or(i32::MAX);
    labels
        .iter()
        .take(MAX_LABELS)
        .map(|label| {
            let rect = label.rect;
            (
                label.number,
                rect.x,
                rect.y,
                size(rect.width),
                size(rect.height),
            )
        })
        .collect()
}

pub(crate) fn status_code(status: WidgetStatus) -> u32 {
    match status {
        WidgetStatus::Idle => 0,
        WidgetStatus::Listening => 1,
        WidgetStatus::Dictating => 2,
        WidgetStatus::Working => 3,
    }
}

pub(crate) fn language_code(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => "es",
        Lang::En => "en",
    }
}

pub(crate) fn scroll_steps(scroll: Scroll) -> i32 {
    match scroll {
        Scroll::Up => -3,
        Scroll::Down => 3,
    }
}

/// The arguments of `PressKeys`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyPress {
    pub modifiers: u32,
    pub keysym: u32,
}

/// The keys of a spoken or typed command. Only [`Key::Enter`] gives Return.
pub(crate) fn command_key(key: Key) -> KeyPress {
    let (modifiers, keysym) = match key {
        Key::Enter => (0, 0xff0d),
        Key::Tab => (0, 0xff09),
        Key::Escape => (0, 0xff1b),
        Key::ArrowUp => (0, 0xff52),
        Key::ArrowDown => (0, 0xff54),
        Key::CtrlC => (CONTROL, u32::from(b'c')),
    };
    KeyPress { modifiers, keysym }
}

/// The keys of a configured chord. `None` for a key outside the contract, Return
/// included.
pub(crate) fn chord_key(chord: &Chord) -> Option<KeyPress> {
    let keysym = match chord.key.as_str() {
        "space" => 0x20,
        "BackSpace" => 0xff08,
        "Tab" => 0xff09,
        "Escape" => 0xff1b,
        "Home" => 0xff50,
        "Left" => 0xff51,
        "Up" => 0xff52,
        "Right" => 0xff53,
        "Down" => 0xff54,
        "Page_Up" => 0xff55,
        "Page_Down" => 0xff56,
        "End" => 0xff57,
        "Delete" => 0xffff,
        key => match key.as_bytes() {
            [byte] if byte.is_ascii_alphanumeric() => u32::from(byte.to_ascii_lowercase()),
            [b'F', digits @ ..] if digits.iter().all(u8::is_ascii_digit) => {
                let number: u32 = key[1..].parse().ok()?;
                if !(1..=12).contains(&number) {
                    return None;
                }
                0xffbe + number - 1
            }
            _ => return None,
        },
    };
    let modifiers = [
        (chord.shift, SHIFT),
        (chord.ctrl, CONTROL),
        (chord.alt, ALT),
        (chord.logo, SUPER),
    ]
    .into_iter()
    .filter_map(|(held, bit)| held.then_some(bit))
    .sum();
    Some(KeyPress { modifiers, keysym })
}

/// Splits text into `TypeText` requests. Control characters and line breaks become
/// spaces, so text cannot press Enter.
pub(crate) fn text_parts(text: &str) -> Vec<String> {
    let chars: Vec<char> = text
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    chars
        .chunks(MAX_TEXT)
        .map(|part| part.iter().collect())
        .collect()
}

/// How long to wait for `TypeText`.
pub(crate) fn typing_time(text: &str) -> Duration {
    let characters = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
    Duration::from_secs(5) + Duration::from_millis(30).saturating_mul(characters)
}

/// The contract's name of a D-Bus error; anything else counts as `Failed`.
pub(crate) fn error_code(name: &str) -> &str {
    name.strip_prefix(ERROR_PREFIX).unwrap_or("Failed")
}

/// Explains why `Hello` failed. `detail` is the extension's own message.
pub(crate) fn hello_problem(code: &str, detail: &str) -> String {
    match code {
        "NotAuthorized" => "the GNOME extension refused this program; it only accepts the \
             installed one, so run `dilo install` and start ~/.local/bin/dilo"
            .to_owned(),
        "UnsupportedVersion" => format!(
            "Dilo and its GNOME extension do not match ({detail}); update the older one, for \
             the extension with `dilo install-gnome-extension`, then log out and back in"
        ),
        "InputBlocked" => {
            "the GNOME extension is not available while the screen is locked".to_owned()
        }
        _ => format!("the GNOME extension could not start a session: {code}"),
    }
}

/// Explains why the extension did not appear at startup.
pub(crate) fn missing_problem(installed: bool) -> String {
    if installed {
        format!(
            "the Dilo GNOME extension is installed but not running; run `gnome-extensions \
             enable {EXTENSION_UUID}`, and log out and back in first if you just installed it \
             (`gnome-extensions info {EXTENSION_UUID}` shows its state)"
        )
    } else {
        format!(
            "the Dilo GNOME extension is not installed; run `dilo install-gnome-extension`, log \
             out and back in, then run `gnome-extensions enable {EXTENSION_UUID}`"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::labels::Target;

    #[test]
    fn windows_keep_the_frame_and_what_the_scan_needs() {
        let info = window_info((
            7,
            42,
            "org.gnome.ptyxis".to_owned(),
            0,
            (-126, 123, 800, 600),
            (-152, 100, 852, 652),
            1.0,
            1.5,
            0,
        ));
        assert_eq!((info.window, info.pid), (7, 42));
        assert!(crate::core::is_terminal_class(&info.class));
        let frame = Rect {
            x: -126,
            y: 123,
            width: 800,
            height: 600,
        };
        assert_eq!(info.geometry, frame);
        let surface = info.surface.unwrap();
        assert_eq!(surface.origin(frame, (0, 0, 852, 652)), Some((-152, 100)));
    }

    #[test]
    fn unusable_scales_and_sizes_are_replaced() {
        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let rect = (0, 0, -5, 10);
            let info = window_info((1, 1, String::new(), 0, rect, rect, scale, 1.0, -1));
            assert_eq!(info.surface.unwrap().scale, 1.0);
            assert_eq!(info.geometry.width, 0);
        }
    }

    #[test]
    fn every_chord_key_of_the_settings_has_a_keysym() {
        let key = |text: &str| chord_key(&text.parse::<Chord>().unwrap());
        let press = |modifiers, keysym| Some(KeyPress { modifiers, keysym });
        assert_eq!(key("ctrl+shift+W"), press(CONTROL | SHIFT, 0x77));
        assert_eq!(key("super+alt+9"), press(SUPER | ALT, 0x39));
        assert_eq!(key("ctrl+Page_Down"), press(CONTROL, 0xff56));
        assert_eq!(key("F1"), press(0, 0xffbe));
        assert_eq!(key("F12"), press(0, 0xffc9));
        assert_eq!(key("f"), press(0, 0x66));
        for name in [
            "BackSpace",
            "Delete",
            "Tab",
            "Escape",
            "space",
            "Home",
            "End",
            "Page_Up",
            "Up",
            "Down",
            "Left",
            "Right",
            "F2",
            "F11",
        ] {
            assert!(key(name).is_some(), "{name}");
        }
        let named = |key: &str| Chord {
            ctrl: false,
            shift: false,
            alt: false,
            logo: false,
            key: key.to_owned(),
        };
        for name in ["Return", "F0", "F13", "", "ñ"] {
            assert_eq!(chord_key(&named(name)), None, "{name}");
        }
    }

    #[test]
    fn only_the_enter_command_presses_return() {
        for key in [
            Key::Tab,
            Key::Escape,
            Key::ArrowUp,
            Key::ArrowDown,
            Key::CtrlC,
        ] {
            assert_ne!(command_key(key).keysym, 0xff0d);
        }
        let enter = KeyPress {
            modifiers: 0,
            keysym: 0xff0d,
        };
        assert_eq!(command_key(Key::Enter), enter);
    }

    #[test]
    fn text_is_cleaned_and_split_by_characters() {
        assert_eq!(text_parts("a\nb\r\u{2028}ñ\0"), ["a b  ñ "]);
        assert!(text_parts("").is_empty());
        let parts = text_parts(&"ñ".repeat(MAX_TEXT + 1));
        let lengths: Vec<usize> = parts.iter().map(|part| part.chars().count()).collect();
        assert_eq!(lengths, [MAX_TEXT, 1]);
        assert_eq!(typing_time("ññ"), Duration::from_millis(5060));
    }

    #[test]
    fn labels_are_limited_and_keep_their_numbers() {
        let label = Label {
            number: 3,
            rect: Rect {
                x: -4,
                y: 5,
                width: u32::MAX,
                height: 7,
            },
            target: Target::Point,
        };
        assert_eq!(wire_labels(&[label]), [(3, -4, 5, i32::MAX, 7)]);
        assert_eq!(wire_labels(&vec![label; 1001]).len(), 1000);
    }

    #[test]
    fn errors_are_explained() {
        assert_eq!(error_code("com.manaseslovera.Dilo.Error.Stale"), "Stale");
        assert_eq!(error_code("org.freedesktop.DBus.Error.NoReply"), "Failed");
        assert!(hello_problem("NotAuthorized", "").contains("dilo install"));
        let old = hello_problem("UnsupportedVersion", "the extension is older than Dilo");
        assert!(old.contains("the extension is older"));
        assert!(missing_problem(false).contains("dilo install-gnome-extension"));
        assert!(missing_problem(true).contains("gnome-extensions enable"));
    }
}
