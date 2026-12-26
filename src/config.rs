//! TOML settings, application aliases and per-application key maps.
//!
//! An invalid setting is reported and keeps its default; the rest still applies.
//!
//! ```toml
//! listening_timeout_secs = 10
//! min_confidence = 0.6
//! end_silence_ms = 160          # silence that ends a command
//! primary_language = "es"       # or "en"; wins if nothing else decides
//! microphone = "Headset"      # default: follow the system input
//! wake_word = true            # false: only Super+Space activates voice commands
//! floating_logo = true        # small logo at top center of the primary monitor
//! floating_logo_scale = 2     # whole number 1 to 8; 2 draws the logo at 64x64
//!
//! [apps]
//! navegador = "google-chrome" # Chrome always gets --force-renderer-accessibility
//!
//! [keys."ptyxis"]   # window class, or "default"
//! delete_word = "ctrl+w"
//! next_tab = "ctrl+Page_Down"
//! previous_tab = "ctrl+Page_Up"
//! close_tab = "ctrl+shift+w"
//! ```

use std::{
    collections::BTreeMap,
    env, fmt, fs, io,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use toml::{Table, Value};

use crate::command::{Apps, Lang, fold};

/// Modifiers plus one key, such as `ctrl+shift+w`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub logo: bool,
    /// An X keysym name, such as `w` or `Page_Down`.
    pub key: String,
}

/// Named keys accepted in a chord. Enter is left out: Dilo never adds it by itself.
const NAMED_KEYS: &[&str] = &[
    "BackSpace",
    "Delete",
    "Tab",
    "Escape",
    "space",
    "Home",
    "End",
    "Page_Up",
    "Page_Down",
    "Up",
    "Down",
    "Left",
    "Right",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
];

impl FromStr for Chord {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
        let key = parts.pop().unwrap_or_default();
        let single = key.len() == 1 && key.bytes().all(|b| b.is_ascii_alphanumeric());
        if !single && !NAMED_KEYS.contains(&key) {
            return Err(format!("unknown key {key:?} in {text:?}"));
        }
        let mut chord = Self {
            ctrl: false,
            shift: false,
            alt: false,
            logo: false,
            key: key.to_owned(),
        };
        for part in parts {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" => chord.ctrl = true,
                "shift" => chord.shift = true,
                "alt" => chord.alt = true,
                "super" => chord.logo = true,
                _ => return Err(format!("unknown modifier {part:?} in {text:?}")),
            }
        }
        Ok(chord)
    }
}

/// The keys that differ between applications.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyMap {
    pub delete_word: Chord,
    pub next_tab: Chord,
    pub previous_tab: Chord,
    pub close_tab: Chord,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub listening_timeout: Duration,
    /// Recognitions below this are ignored.
    pub min_confidence: f32,
    /// Silence that ends a command.
    pub end_silence: Duration,
    /// Wins when the two speech models disagree and nothing else decides.
    pub primary_language: Lang,
    /// `None` follows the system default input.
    pub microphone: Option<String>,
    /// Whether the wake phrase "dilo" or "hey dilo" can activate listening while idle.
    pub wake_word: bool,
    /// Whether the small floating logo widget is shown.
    pub floating_logo: bool,
    /// Integer multiplier for the floating logo (2 draws 64x64).
    pub floating_logo_scale: u32,
    pub apps: Apps,
    /// By lowercase window class; see [`Config::keys_for`].
    keys: BTreeMap<String, KeyMap>,
    default_keys: KeyMap,
    /// Defaults for terminal window classes, which differ from desktop apps.
    terminal_keys: KeyMap,
}

fn chord(ctrl: bool, shift: bool, key: &str) -> Chord {
    Chord {
        ctrl,
        shift,
        alt: false,
        logo: false,
        key: key.to_owned(),
    }
}

/// Finds the built Sideboard binary under `home`, release before debug.
pub fn detect_sideboard(home: &Path) -> Option<PathBuf> {
    ["release", "debug"]
        .into_iter()
        .map(|profile| {
            home.join("dev/sideboard/target")
                .join(profile)
                .join("sideboard")
        })
        .find(|path| path.is_file())
}

/// The Sideboard program used by the default aliases: the detected binary, or the
/// configured name when it has not been built there.
fn default_sideboard() -> String {
    env::var_os("HOME")
        .and_then(|home| detect_sideboard(Path::new(&home)))
        .map_or_else(
            || "sideboard".to_owned(),
            |path| path.to_string_lossy().into_owned(),
        )
}

impl Default for Config {
    fn default() -> Self {
        let chrome: &[&str] = &["google-chrome", "--force-renderer-accessibility"];
        let sideboard = default_sideboard();
        let apps = [
            ("chrome", chrome.to_vec()),
            ("navegador", chrome.to_vec()),
            ("terminal", vec!["ptyxis", "--new-window"]),
            ("editor", vec!["zed"]),
            ("zed", vec!["zed"]),
            ("spotify", vec!["spotify"]),
            ("claude", vec!["claude-desktop"]),
            ("sideboard", vec![sideboard.as_str()]),
            ("pizarra", vec![sideboard.as_str()]),
            ("agentes", vec!["ptyxis", "--", "herdr"]),
        ]
        .into_iter()
        .map(|(alias, argv)| {
            let argv = argv.into_iter().map(str::to_owned).collect();
            (alias.to_owned(), argv)
        })
        .collect();
        let default_keys = KeyMap {
            delete_word: chord(true, false, "BackSpace"),
            next_tab: chord(true, false, "Page_Down"),
            previous_tab: chord(true, false, "Page_Up"),
            close_tab: chord(true, false, "w"),
        };
        // In a terminal, Ctrl+W deletes a word and Ctrl+Shift+W closes the tab.
        let terminal = KeyMap {
            delete_word: chord(true, false, "w"),
            close_tab: chord(true, true, "w"),
            ..default_keys.clone()
        };
        Self {
            listening_timeout: Duration::from_secs(10),
            min_confidence: 0.6,
            end_silence: Duration::from_millis(160),
            primary_language: Lang::Es,
            microphone: None,
            wake_word: true,
            floating_logo: true,
            floating_logo_scale: 2,
            apps,
            keys: BTreeMap::new(),
            default_keys,
            terminal_keys: terminal,
        }
    }
}

/// Chrome only exposes clickable elements to AT-SPI with this flag.
pub const CHROME_ACCESSIBILITY_FLAG: &str = "--force-renderer-accessibility";

/// Whether `program` is a Chrome binary that Dilo launches.
pub fn is_chrome_program(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                "google-chrome"
                    | "google-chrome-stable"
                    | "google-chrome-beta"
                    | "google-chrome-unstable"
                    | "chromium"
                    | "chromium-browser"
                    | "chrome"
            )
        })
}

/// Adds the accessibility flag whenever Dilo launches Chrome, unless it is
/// already present. This also covers a user alias such as `navegador = "google-chrome"`.
pub fn chrome_argv(argv: &[String]) -> Vec<String> {
    let mut argv = argv.to_vec();
    if argv
        .first()
        .is_some_and(|program| is_chrome_program(program))
        && !argv.iter().any(|arg| arg == CHROME_ACCESSIBILITY_FLAG)
    {
        argv.push(CHROME_ACCESSIBILITY_FLAG.to_owned());
    }
    argv
}

/// A setting that could not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    /// The dotted name of the setting, or the file path.
    pub setting: String,
    pub problem: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "config: {}: {}; using the default",
            self.setting, self.problem
        )
    }
}

impl std::error::Error for ConfigError {}

/// `$XDG_CONFIG_HOME/dilo/config.toml`, falling back to `~/.config`.
pub fn default_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".config")))?;
    Some(base.join("dilo/config.toml"))
}

impl Config {
    /// Reads the file. A missing file is not an error.
    pub fn load(path: &Path) -> (Self, Vec<ConfigError>) {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(error) => {
                let error = ConfigError {
                    setting: path.display().to_string(),
                    problem: error.to_string(),
                };
                (Self::default(), vec![error])
            }
        }
    }

    /// Applies the settings in `text` over the defaults.
    pub fn parse(text: &str) -> (Self, Vec<ConfigError>) {
        let mut config = Self::default();
        let mut errors = Errors(Vec::new());
        let table = match text.parse::<Table>() {
            Ok(table) => table,
            Err(error) => {
                errors.add("file", error.to_string());
                return (config, errors.0);
            }
        };
        for (name, value) in &table {
            match name.as_str() {
                "listening_timeout_secs" => match value.as_integer() {
                    Some(secs @ 1..=600) => {
                        config.listening_timeout = Duration::from_secs(secs.unsigned_abs());
                    }
                    _ => errors.add(name, "expected a whole number from 1 to 600"),
                },
                "min_confidence" => {
                    let number = value
                        .as_float()
                        .or_else(|| value.as_integer().map(|n| n as f64));
                    match number {
                        Some(n) if (0.0..=1.0).contains(&n) => config.min_confidence = n as f32,
                        _ => errors.add(name, "expected a number from 0 to 1"),
                    }
                }
                "end_silence_ms" => match value.as_integer() {
                    Some(millis @ 100..=2000) => {
                        config.end_silence = Duration::from_millis(millis.unsigned_abs());
                    }
                    _ => errors.add(name, "expected a whole number from 100 to 2000"),
                },
                "primary_language" => match value.as_str() {
                    Some("es") => config.primary_language = Lang::Es,
                    Some("en") => config.primary_language = Lang::En,
                    _ => errors.add(name, "expected \"es\" or \"en\""),
                },
                "microphone" => match value.as_str() {
                    Some(device) if !device.trim().is_empty() => {
                        config.microphone = Some(device.to_owned());
                    }
                    _ => errors.add(name, "expected a device name"),
                },
                "wake_word" => match value.as_bool() {
                    Some(enabled) => config.wake_word = enabled,
                    None => errors.add(name, "expected true or false"),
                },
                "floating_logo" => match value.as_bool() {
                    Some(enabled) => config.floating_logo = enabled,
                    None => errors.add(name, "expected true or false"),
                },
                "floating_logo_scale" => match value.as_integer() {
                    Some(scale @ 1..=8) => config.floating_logo_scale = scale as u32,
                    _ => errors.add(name, "expected a whole number from 1 to 8"),
                },
                "apps" => config.parse_apps(value, &mut errors),
                "keys" => config.parse_keys(value, &mut errors),
                _ => errors.add(name, "unknown setting"),
            }
        }
        (config, errors.0)
    }

    /// The key map for a window class, compared without case. A terminal class
    /// without its own entry starts from the terminal defaults (Ctrl+W and
    /// Ctrl+Shift+W), not from the desktop defaults.
    pub fn keys_for(&self, window_class: &str) -> &KeyMap {
        if let Some(map) = self.keys.get(&window_class.to_lowercase()) {
            return map;
        }
        if crate::core::is_terminal_class(window_class) {
            &self.terminal_keys
        } else {
            &self.default_keys
        }
    }

    fn parse_apps(&mut self, value: &Value, errors: &mut Errors) {
        let Some(apps) = value.as_table() else {
            return errors.add("apps", "expected a table");
        };
        for (alias, value) in apps {
            let argv = match value {
                Value::String(program) => Some(vec![program.clone()]),
                Value::Array(items) => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect(),
                _ => None,
            };
            let alias_folded = fold(alias);
            match argv {
                Some(argv)
                    if !alias_folded.is_empty()
                        && argv.first().is_some_and(|program| !program.is_empty()) =>
                {
                    self.apps.insert(alias_folded, argv);
                }
                _ => errors.add(
                    &format!("apps.{alias}"),
                    "expected a program or a list of a program and its arguments",
                ),
            }
        }
    }

    fn parse_keys(&mut self, value: &Value, errors: &mut Errors) {
        let Some(classes) = value.as_table() else {
            return errors.add("keys", "expected a table");
        };
        // "default" goes first, because new classes start from it.
        let (default, others): (Vec<_>, Vec<_>) =
            classes.iter().partition(|(class, _)| *class == "default");
        for (class, value) in default.into_iter().chain(others) {
            let Some(entries) = value.as_table() else {
                errors.add(&format!("keys.{class}"), "expected a table");
                continue;
            };
            let key = class.to_lowercase();
            let base = match self.keys.get(&key) {
                Some(map) if class != "default" => map.clone(),
                _ if class == "default" => self.default_keys.clone(),
                _ if crate::core::is_terminal_class(class) => self.terminal_keys.clone(),
                _ => self.default_keys.clone(),
            };
            let mut map = base.clone();
            for (action, value) in entries {
                let setting = format!("keys.{class}.{action}");
                let slot = match action.as_str() {
                    "delete_word" => &mut map.delete_word,
                    "next_tab" => &mut map.next_tab,
                    "previous_tab" => &mut map.previous_tab,
                    "close_tab" => &mut map.close_tab,
                    _ => {
                        errors.add(&setting, "unknown setting");
                        continue;
                    }
                };
                match value.as_str().map(Chord::from_str) {
                    Some(Ok(chord)) => *slot = chord,
                    Some(Err(problem)) => errors.add(&setting, problem),
                    None => errors.add(&setting, "expected text such as \"ctrl+w\""),
                }
            }
            if class == "default" {
                self.default_keys = map;
            } else if map != base {
                self.keys.insert(key, map);
            }
        }
    }
}

struct Errors(Vec<ConfigError>);

impl Errors {
    fn add(&mut self, setting: &str, problem: impl Into<String>) {
        self.0.push(ConfigError {
            setting: setting.to_owned(),
            problem: problem.into(),
        });
    }
}
