//! End-to-end test on a private headless GNOME Shell, D-Bus session and home.
//!
//! Skips when a tool is missing, unless `DILO_REQUIRE_GNOME` is set. Never touches
//! the user's session, settings or installed files.

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const PRIVATE_ENV: &str = "DILO_GNOME_APP_PRIVATE";
const TEST_NAME: &str = "gnome_app_end_to_end";
const DILO_UUID: &str = "dilo@manaseslovera.com";
const HELPER_UUID: &str = "dilo-test-helper@manaseslovera.com";
const WAIT: Duration = Duration::from_secs(20);

fn succeeds(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn missing() -> Vec<&'static str> {
    let mut missing: Vec<&str> = [
        "gnome-shell",
        "dbus-run-session",
        "Xwayland",
        "gdbus",
        "glib-compile-schemas",
    ]
    .into_iter()
    .filter(|tool| !succeeds("sh", &["-c", "command -v \"$0\"", tool]))
    .collect();
    for (name, version) in [("GTK 3 for Python", "3.0"), ("GTK 4 for Python", "4.0")] {
        let code = format!(
            "import gi; gi.require_version('Gtk', '{version}'); from gi.repository import Gtk"
        );
        if !succeeds("python3", &["-c", &code]) {
            missing.push(name);
        }
    }
    missing
}

#[test]
fn gnome_app_end_to_end() {
    let missing = missing();
    if !missing.is_empty() {
        assert!(
            std::env::var_os("DILO_REQUIRE_GNOME").is_none(),
            "missing: {missing:?}"
        );
        eprintln!("SKIP {TEST_NAME}: missing {missing:?}");
        return;
    }
    if let Some(root) = std::env::var_os(PRIVATE_ENV) {
        run_private(Path::new(&root));
        return;
    }

    let root = std::env::temp_dir().join(format!("dilo-gnome-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let home = root.join("home");
    let run = root.join("run");
    for dir in [&home, &run] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::set_permissions(&run, fs::Permissions::from_mode(0o700)).unwrap();

    let mut command = Command::new("dbus-run-session");
    command
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
        .env(PRIVATE_ENV, &root)
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &run)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("GSETTINGS_BACKEND", "keyfile")
        .env("GIO_USE_VFS", "local")
        // No microphone.
        .env("PULSE_SERVER", "unix:/nonexistent-dilo-e2e");
    for name in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "XDG_SESSION_ID",
        "DBUS_STARTER_ADDRESS",
        "DBUS_STARTER_BUS_TYPE",
        "AT_SPI_BUS_ADDRESS",
        "NO_AT_BRIDGE",
    ] {
        command.env_remove(name);
    }
    let status = command.status().expect("start private D-Bus session");
    if status.success() {
        // The document portal can take a moment to unmount its directory.
        wait_for("the session files to go", || fs::remove_dir_all(&root).ok());
    }
    assert!(
        status.success(),
        "private end-to-end test failed; see {}",
        root.display()
    );
}

struct Proc(Child);

impl Proc {
    fn spawn(command: &mut Command) -> Self {
        Self(command.spawn().expect("start process"))
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        // SIGTERM first, so that Shell stops Xwayland.
        succeeds("kill", &[&self.0.id().to_string()]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !matches!(self.0.try_wait(), Ok(None)) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Repeats `probe` until it gives a value.
fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn gdbus(dest: &str, path: &str, method: &str, args: &[&str]) -> Output {
    Command::new("gdbus")
        .args(["call", "--session", "--dest", dest, "--object-path", path])
        .args(["--method", method])
        .args(args)
        .output()
        .expect("run gdbus")
}

fn helper(method: &str, args: &[&str]) -> Output {
    gdbus(
        "com.manaseslovera.DiloTest.Helper",
        "/com/manaseslovera/DiloTest/Helper",
        &format!("com.manaseslovera.DiloTest.Helper.{method}"),
        args,
    )
}

/// The number of Dilo's actors on screen.
fn drawn() -> u32 {
    let output = helper("Drawn", &[]);
    assert!(output.status.success(), "Drawn failed");
    // "(uint32 3,)"
    String::from_utf8_lossy(&output.stdout)
        .trim_matches(|c: char| "(),\n".contains(c))
        .trim_start_matches("uint32 ")
        .parse()
        .expect("a count")
}

fn set_extension(method: &str) {
    let output = gdbus(
        "org.gnome.Shell",
        "/org/gnome/Shell",
        &format!("org.gnome.Shell.Extensions.{method}"),
        &[DILO_UUID],
    );
    assert!(output.status.success(), "{method} failed");
}

/// The environment of the headless session.
struct Session {
    root: PathBuf,
    dilo: PathBuf,
    x_display: String,
    x_authority: PathBuf,
}

impl Session {
    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env("WAYLAND_DISPLAY", "dilo-test")
            .env("DISPLAY", &self.x_display)
            .env("XAUTHORITY", &self.x_authority)
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CURRENT_DESKTOP", "GNOME")
            .env("LIBGL_ALWAYS_SOFTWARE", "1");
        command
    }

    /// `dilo cmd <phrase>`: the result, or the error.
    fn cmd(&self, phrase: &str) -> Result<String, String> {
        let output = self
            .command(&self.dilo)
            .args(["cmd", phrase])
            .output()
            .expect("run dilo cmd");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
        if output.status.success() {
            Ok(text(&output.stdout))
        } else {
            Err(text(&output.stderr))
        }
    }

    fn ok(&self, phrase: &str) -> String {
        self.cmd(phrase)
            .unwrap_or_else(|error| panic!("`{phrase}` failed: {error}"))
    }

    /// Waits for labels on the entry and the button, and returns how many there are.
    fn labels(&self) -> u32 {
        wait_for("labels", || {
            let result = self.cmd("etiquetas");
            println!("etiquetas: {result:?}");
            let result = result.ok()?;
            let count = result.strip_prefix("labels: ")?.parse().ok()?;
            (count >= 2).then_some(count)
        })
    }

    fn start_dilo(&self) -> Proc {
        let log = fs::File::create(self.root.join("dilo.log")).unwrap();
        let dilo = Proc::spawn(
            self.command(&self.dilo)
                .arg("run")
                .stdout(log.try_clone().unwrap())
                .stderr(log),
        );
        wait_for("Dilo", || self.cmd("para").ok());
        dilo
    }

    fn start_app(&self, version: &str, backend: &str, name: &str) -> App {
        let output = self.root.join(format!("{name}.out"));
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gnome_app.py");
        let child = Proc::spawn(
            self.command(Path::new("python3"))
                .arg(fixture)
                .args([version, name])
                .env("GDK_BACKEND", backend)
                .stdout(fs::File::create(&output).unwrap()),
        );
        let app = App {
            _child: child,
            output,
        };
        app.wait_line("READY");
        // Let the window finish appearing.
        thread::sleep(Duration::from_millis(500));
        app
    }
}

struct App {
    _child: Proc,
    output: PathBuf,
}

impl App {
    fn read(&self) -> String {
        fs::read_to_string(&self.output).unwrap_or_default()
    }

    /// The entry's content.
    fn text(&self) -> String {
        let output = self.read();
        let last = output.lines().rev().find_map(|l| l.strip_prefix("TEXT "));
        last.unwrap_or_default().to_owned()
    }

    fn wait_line(&self, line: &str) {
        wait_for(&format!("{line:?} in {}", self.output.display()), || {
            self.read().lines().any(|l| l == line).then_some(())
        });
    }

    fn wait_text(&self, text: &str) {
        wait_for(
            &format!("text {text:?} in {}", self.output.display()),
            || (self.text() == text).then_some(()),
        );
    }
}

fn write_settings(home: &Path) {
    let settings = home.join(".config/glib-2.0/settings");
    fs::create_dir_all(&settings).unwrap();
    fs::write(
        settings.join("keyfile"),
        format!(
            "[org/gnome/shell]\n\
             enabled-extensions=['{DILO_UUID}', '{HELPER_UUID}']\n\
             disable-user-extensions=false\n\
             welcome-dialog-last-shown-version='99'\n\
             [org/gnome/desktop/input-sources]\n\
             sources=[('xkb', 'us')]\n\
             [org/gnome/desktop/interface]\n\
             toolkit-accessibility=true\n"
        ),
    )
    .unwrap();
}

fn run_private(root: &Path) {
    let home = root.join("home");
    write_settings(&home);

    // The extension accepts only the program that `dilo install` puts here.
    let built = Path::new(env!("CARGO_BIN_EXE_dilo"));
    let dilo = home.join(".local/bin/dilo");
    for (program, command) in [(built, "install"), (&dilo, "install-gnome-extension")] {
        let status = Command::new(program).arg(command).status().unwrap();
        assert!(status.success(), "dilo {command} failed");
    }
    let helper_dir = home
        .join(".local/share/gnome-shell/extensions")
        .join(HELPER_UUID);
    fs::create_dir_all(&helper_dir).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gnome_helper");
    for file in ["metadata.json", "extension.js"] {
        fs::copy(fixtures.join(file), helper_dir.join(file)).unwrap();
    }

    let log_path = root.join("shell.log");
    let log = fs::File::create(&log_path).unwrap();
    let _shell = Proc::spawn(
        Command::new("gnome-shell")
            .args(["--headless", "--virtual-monitor", "1280x800"])
            .args(["--wayland-display", "dilo-test"])
            // Keeps the Shell away from the machine's logind and display manager.
            .env(
                "DBUS_SYSTEM_BUS_ADDRESS",
                std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap(),
            )
            .stdout(log.try_clone().unwrap())
            .stderr(log),
    );
    let x_display = wait_for("Xwayland", || {
        let log = fs::read_to_string(&log_path).ok()?;
        let rest = log.split_once("public X11 display ")?.1;
        Some(rest.split([',', ' ']).next()?.to_owned())
    });
    let x_authority = wait_for("the X authority file", || {
        fs::read_dir(root.join("run"))
            .ok()?
            .filter_map(Result::ok)
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".mutter-Xwaylandauth")
            })
            .map(|e| e.path())
    });
    // The startup animation and the overview must be over.
    wait_for("a settled Shell", || {
        let output = helper("Settle", &[]);
        String::from_utf8_lossy(&output.stdout)
            .starts_with("(true")
            .then_some(())
    });

    let session = Session {
        root: root.to_path_buf(),
        dilo,
        x_display,
        x_authority,
    };
    let mut dilo = session.start_dilo();

    for (version, backend, name) in [
        ("4.0", "wayland", "gtk4_wayland"),
        ("3.0", "wayland", "gtk3_wayland"),
        ("3.0", "x11", "gtk3_xwayland"),
        ("4.0", "x11", "gtk4_xwayland"),
    ] {
        println!("case {name}");
        let app = session.start_app(version, backend, name);
        session.ok("escribe hola canción ñandú");
        app.wait_text("hola canción ñandú");
        session.ok("borra");
        app.wait_text("hola canción ");
        session.ok("enter");
        app.wait_line("ENTER");
        let count = session.labels();
        // The button is the last in reading order.
        session.ok(&format!("clic {count}"));
        app.wait_line("CLICKED");
        if backend == "x11" {
            // The accented text was pasted, and the clipboard is back.
            app.wait_line("CLIPBOARD previous");
        }
        session.ok("baja");
        app.wait_line("SCROLL");
        session.ok("para");
    }

    println!("case click with the pointer in a corner");
    let app = session.start_app("4.0", "wayland", "corners");
    let clicks = || app.read().lines().filter(|line| *line == "CLICKED").count();
    // Corners of the 1280x800 monitor from which one step down and right leaves it. Not
    // 0,0: warping into the hot corner can itself open the overview. The pointer starts
    // there on the CI runner, so the first click above covers it.
    for (done, (x, y)) in [("1279", "0"), ("0", "799")].into_iter().enumerate() {
        let count = session.labels();
        assert!(helper("Warp", &[x, y]).status.success());
        // The warp takes effect a moment later.
        wait_for(&format!("the pointer at {x},{y}"), || {
            let output = helper("Pointer", &[]);
            (String::from_utf8_lossy(&output.stdout).trim() == format!("({x}, {y})")).then_some(())
        });
        session.ok(&format!("clic {count}"));
        wait_for(&format!("a click from {x},{y}"), || {
            (clicks() > done).then_some(())
        });
    }
    drop(app);

    println!("case focus change while typing");
    let app = session.start_app("4.0", "wayland", "focus");
    let long = "a".repeat(3000);
    thread::scope(|scope| {
        let typing = scope.spawn(|| session.cmd(&format!("escribe {long}")));
        wait_for("typing to start", || (!app.text().is_empty()).then_some(()));
        assert!(helper("Minimize", &[]).status.success());
        let result = typing.join().unwrap();
        assert!(result.is_err(), "typing went on: {result:?}");
    });
    assert!(app.text().len() < long.len());
    drop(app);

    println!("case extension disabled while running");
    let app = session.start_app("4.0", "wayland", "disable");
    session.labels();
    assert!(drawn() > 0);
    set_extension("DisableExtension");
    wait_for("an empty screen", || (drawn() == 0).then_some(()));
    assert!(session.cmd("escribe nada").is_err());
    set_extension("EnableExtension");
    session.labels();
    assert_eq!(app.text(), "");

    println!("case Dilo killed");
    assert!(drawn() > 0);
    dilo.0.kill().unwrap();
    dilo.0.wait().unwrap();
    wait_for("an empty screen", || (drawn() == 0).then_some(()));
}
