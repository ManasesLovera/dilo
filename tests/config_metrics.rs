use std::{
    path::Path,
    time::{Duration, Instant},
};

use dilo::{
    command::Lang,
    config::{Chord, Config},
    metrics::{CommandId, Metrics, Stats, Step},
};

#[test]
fn settings_override_defaults() {
    let (config, errors) = Config::parse(
        r#"
        listening_timeout_secs = 20
        min_confidence = 1
        end_silence_ms = 250
        primary_language = "en"
        microphone = "Headset"
        wake_word = false
        floating_logo = false
        floating_logo_scale = 3
        [apps]
        "Música" = "spotify"
        terminal = ["xterm", "-fg", "white"]
        [keys.kitty]
        delete_word = "alt+BackSpace"
        [keys.default]
        close_tab = "ctrl+F4"
        [keys.ptyxis]
        next_tab = "super+n"
        "#,
    );
    assert_eq!(errors, []);
    assert_eq!(config.listening_timeout, Duration::from_secs(20));
    assert_eq!(config.min_confidence, 1.0);
    assert_eq!(config.end_silence, Duration::from_millis(250));
    assert_eq!(config.primary_language, Lang::En);
    assert_eq!(config.microphone.as_deref(), Some("Headset"));
    assert!(!config.wake_word);
    assert!(Config::default().wake_word);
    assert!(!config.floating_logo);
    assert!(Config::default().floating_logo);
    assert_eq!(config.floating_logo_scale, 3);
    assert_eq!(Config::default().floating_logo_scale, 2);
    assert_eq!(config.apps["musica"], ["spotify"]);
    assert_eq!(config.apps["terminal"], ["xterm", "-fg", "white"]);
    assert_eq!(config.apps["editor"], ["zed"]);

    let chord = |text: &str| text.parse::<Chord>().unwrap();
    // A terminal class starts from the terminal defaults, even without its own entry.
    assert_eq!(config.keys_for("Kitty").delete_word, chord("alt+BackSpace"));
    assert_eq!(config.keys_for("kitty").close_tab, chord("ctrl+shift+w"));
    assert_eq!(config.keys_for("xterm").delete_word, chord("ctrl+w"));
    assert_eq!(config.keys_for("xterm").next_tab, chord("ctrl+Page_Down"));
    assert_eq!(config.keys_for("xterm").previous_tab, chord("ctrl+Page_Up"));
    // A non-terminal new class starts from the user's default map.
    assert_eq!(config.keys_for("other").close_tab, chord("ctrl+F4"));
    // A built-in class keeps what was not overridden.
    assert_eq!(config.keys_for("Ptyxis").next_tab, chord("super+n"));
    assert_eq!(config.keys_for("Ptyxis").delete_word, chord("ctrl+w"));
    assert_eq!(config.keys_for("Ptyxis").close_tab, chord("ctrl+shift+w"));
}

#[test]
fn default_apps_cover_the_users_apps_and_sideboard_is_detected() {
    let apps = Config::default().apps;
    for alias in [
        "chrome",
        "navegador",
        "terminal",
        "claude",
        "zed",
        "editor",
        "spotify",
        "sideboard",
        "pizarra",
    ] {
        assert!(apps.contains_key(alias), "{alias} missing");
    }
    assert!(
        apps["chrome"]
            .iter()
            .any(|arg| arg == dilo::config::CHROME_ACCESSIBILITY_FLAG)
    );
    // Sideboard is not in PATH on this laptop: a built binary is detected.
    let home = std::env::temp_dir().join(format!("dilo-sideboard-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let debug = home.join("dev/sideboard/target/debug");
    std::fs::create_dir_all(&debug).unwrap();
    assert_eq!(dilo::config::detect_sideboard(&home), None);
    let debug_bin = debug.join("sideboard");
    std::fs::write(&debug_bin, b"binary").unwrap();
    assert_eq!(
        dilo::config::detect_sideboard(&home),
        Some(debug_bin.clone())
    );
    let release = home.join("dev/sideboard/target/release");
    std::fs::create_dir_all(&release).unwrap();
    let release_bin = release.join("sideboard");
    std::fs::write(&release_bin, b"binary").unwrap();
    assert_eq!(dilo::config::detect_sideboard(&home), Some(release_bin));
    let _ = std::fs::remove_dir_all(&home);
    // A configured path overrides the detected one.
    let (config, errors) = Config::parse("[apps]\nsideboard = \"/opt/sideboard\"\n");
    assert_eq!(errors, []);
    assert_eq!(config.apps["sideboard"], ["/opt/sideboard"]);
    assert_eq!(config.apps["pizarra"], Config::default().apps["pizarra"]);
}

#[test]
fn each_invalid_setting_is_reported_and_keeps_its_default() {
    let table = [
        ("listening_timeout_secs = 0", "listening_timeout_secs"),
        ("listening_timeout_secs = \"10\"", "listening_timeout_secs"),
        ("min_confidence = 1.5", "min_confidence"),
        ("min_confidence = nan", "min_confidence"),
        ("end_silence_ms = 20", "end_silence_ms"),
        ("primary_language = \"fr\"", "primary_language"),
        ("microphone = \"\"", "microphone"),
        ("wake_word = \"no\"", "wake_word"),
        ("wake_word = 1", "wake_word"),
        ("floating_logo = \"no\"", "floating_logo"),
        ("floating_logo = 1", "floating_logo"),
        ("floating_logo_scale = 0", "floating_logo_scale"),
        ("floating_logo_scale = 9", "floating_logo_scale"),
        ("floating_logo_scale = -2", "floating_logo_scale"),
        ("floating_logo_scale = \"2\"", "floating_logo_scale"),
        ("floating_logo_scale = 2.5", "floating_logo_scale"),
        ("apps = 1", "apps"),
        ("[apps]\nterminal = []", "apps.terminal"),
        ("[apps]\nterminal = [\"x\", 1]", "apps.terminal"),
        ("[keys]\nptyxis = 1", "keys.ptyxis"),
        (
            "[keys.ptyxis]\nclose_tab = \"ctrl+Return\"",
            "keys.ptyxis.close_tab",
        ),
        (
            "[keys.ptyxis]\nclose_tab = \"hyper+w\"",
            "keys.ptyxis.close_tab",
        ),
        ("[keys.ptyxis]\nzoom = \"ctrl+z\"", "keys.ptyxis.zoom"),
        ("colour = true", "colour"),
    ];
    for (text, setting) in table {
        let (config, errors) = Config::parse(text);
        assert_eq!(errors.len(), 1, "{text:?}");
        assert_eq!(errors[0].setting, setting, "{text:?}");
        assert_eq!(config, Config::default(), "{text:?}");
    }
}

#[test]
fn invalid_floating_logo_settings_report_a_clear_error_and_use_defaults() {
    for (text, setting) in [
        ("floating_logo_scale = 0", "floating_logo_scale"),
        ("floating_logo = 1", "floating_logo"),
    ] {
        let (config, errors) = Config::parse(text);
        assert_eq!(config, Config::default(), "{text}");
        assert_eq!(errors.len(), 1, "{text}");
        assert_eq!(errors[0].setting, setting, "{text}");
        let message = errors[0].to_string();
        assert!(message.contains(setting), "{message}");
        assert!(message.contains("using the default"), "{message}");
    }
}

#[test]
fn one_bad_setting_does_not_discard_the_rest() {
    let (config, errors) = Config::parse("min_confidence = 7\nlistening_timeout_secs = 5");
    assert_eq!(errors.len(), 1);
    assert_eq!(config.listening_timeout, Duration::from_secs(5));
}

#[test]
fn broken_and_missing_files() {
    let (config, errors) = Config::parse("not toml [");
    assert_eq!((errors.len(), config), (1, Config::default()));
    let (config, errors) = Config::load(Path::new("/nonexistent/dilo.toml"));
    assert_eq!((errors.len(), config), (0, Config::default()));
    // A directory cannot be read as a file.
    let (_, errors) = Config::load(Path::new("/"));
    assert_eq!(errors.len(), 1);
}

const MS: Duration = Duration::from_millis(1);

#[test]
fn example_settings_file_is_valid_and_matches_the_defaults() {
    let text =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml"))
            .expect("read config.example.toml");
    let (config, errors) = Config::parse(&text);
    assert_eq!(errors, []);
    assert_eq!(config, Config::default());
}

#[test]
fn statistics() {
    assert_eq!(Stats::of(Vec::new()), None);
    let stats = Stats::of((1..=100).rev().map(|n| n * MS).collect()).unwrap();
    assert_eq!(stats.count, 100);
    assert_eq!(stats.median, Duration::from_micros(50_500));
    assert_eq!(stats.p95, 95 * MS);
    assert_eq!(stats.max, 100 * MS);
    let one = Stats::of(vec![3 * MS]).unwrap();
    assert_eq!((one.median, one.p95, one.max), (3 * MS, 3 * MS, 3 * MS));
}

#[test]
fn steps_skip_missing_marks_and_old_records_are_dropped() {
    let mut metrics = Metrics::new(2);
    let start = Instant::now();
    let ids = [CommandId::next(), CommandId::next(), CommandId::next()];
    assert_ne!(ids[0], ids[1]);
    for (i, id) in ids.into_iter().enumerate() {
        metrics.mark(id, Step::SpeechEnd, start);
        metrics.mark(id, Step::Parsed, start + 10 * MS);
        metrics.mark(id, Step::Visible, start + (20 + i as u32) * MS);
        metrics.set_kind(id, "click");
    }
    assert_eq!(metrics.records().count(), 2);
    assert_eq!(metrics.step(Step::Visible).unwrap().max, 12 * MS);
    assert_eq!(
        metrics.between(Step::SpeechEnd, Step::Visible).unwrap().max,
        22 * MS
    );
    assert_eq!(metrics.step(Step::SpeechEnd), None);
    assert_eq!(metrics.report().lines().count(), 2);
    let log = metrics.log();
    assert_eq!(log.lines().count(), 2);
    assert!(log.contains("kind=click"));
    assert!(log.contains("engine=none"));
    assert!(log.contains("result=pending"));
    assert!(log.contains("Visible+"));
}
