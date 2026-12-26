//! End-to-end M1 acceptance test on a private Xvfb + xfwm4 + D-Bus session.
//!
//! Skips cleanly when Xvfb, xfwm4, dbus-run-session, GTK 3 development files or a C
//! compiler are unavailable. Never touches the ambient display or user session.

use std::{
    fs,
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use dilo::{
    ipc::{self, Reply},
    labels::{Rect, grid},
    metrics::Stats,
};
use x11rb::{
    connection::Connection as _,
    protocol::{xproto::*, xtest::ConnectionExt as _},
    rust_connection::RustConnection,
};
use xkeysym::Keysym;

const PRIVATE_ENV: &str = "DILO_TYPED_APP_PRIVATE";
const TEST_NAME: &str = "typed_app_end_to_end";

#[test]
fn typed_app_end_to_end() {
    if !available("Xvfb")
        || !available("xfwm4")
        || !available("dbus-run-session")
        || !available("cc")
        || !available("setxkbmap")
        || !gtk3_available()
    {
        eprintln!(
            "SKIP typed_app_end_to_end: Xvfb, xfwm4, dbus-run-session, cc, setxkbmap and GTK 3 development files are required"
        );
        return;
    }
    if std::env::var_os(PRIVATE_ENV).is_none() {
        let status = Command::new("dbus-run-session")
            .arg("--")
            .arg(std::env::current_exe().expect("integration test executable"))
            .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
            .env(PRIVATE_ENV, "1")
            .env_remove("NO_AT_BRIDGE")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .status()
            .expect("start private D-Bus session");
        assert!(status.success(), "private end-to-end test failed");
        return;
    }
    run_private();
}

struct Proc {
    child: Child,
}

impl Proc {
    fn spawn(command: &mut Command, what: &str) -> Self {
        let child = command
            .spawn()
            .unwrap_or_else(|error| panic!("start {what}: {error}"));
        Self { child }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn signal(&self, signal: &str) {
        let status = Command::new("kill")
            .args([signal, &self.pid().to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill {signal} {} failed", self.pid());
    }

    fn wait_timeout(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop(&mut self) {
        if self.wait_timeout(Duration::from_millis(50)).is_some() {
            return;
        }
        self.signal("-TERM");
        if self.wait_timeout(Duration::from_secs(2)).is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if self.wait_timeout(Duration::from_millis(30)).is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct Display {
    name: String,
    xvfb: Child,
    wm: Option<Proc>,
}

impl Display {
    fn start() -> Option<Self> {
        let mut xvfb = Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "1920x1080x24",
                "-nolisten",
                "tcp",
            ])
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start Xvfb");
        let mut line = String::new();
        let stdout = xvfb.stdout.take().expect("Xvfb displayfd output");
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read Xvfb display number");
        let number = line.trim();
        assert!(!number.is_empty(), "Xvfb returned no display number");
        let name = format!(":{number}");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match RustConnection::connect(Some(&name)) {
                Ok(_) => break,
                Err(error) if Instant::now() >= deadline => {
                    let _ = xvfb.kill();
                    let _ = xvfb.wait();
                    panic!("Xvfb display {name} not ready: {error}");
                }
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
        let mut wm_cmd = Command::new("xfwm4");
        wm_cmd
            .args(["--compositor=off"])
            .env("DISPLAY", &name)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("SESSION_MANAGER")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let wm = Proc::spawn(&mut wm_cmd, "xfwm4");
        let display = Self {
            name,
            xvfb,
            wm: Some(wm),
        };
        assert!(
            display.wait_for_window_manager(),
            "xfwm4 did not become ready"
        );
        Some(display)
    }

    fn wait_for_window_manager(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok((conn, screen_num)) = RustConnection::connect(Some(&self.name)) {
                let root = conn.setup().roots[screen_num].root;
                if let Ok(atom_cookie) = conn.intern_atom(false, b"_NET_SUPPORTING_WM_CHECK")
                    && let Ok(atom_reply) = atom_cookie.reply()
                    && let Ok(cookie) =
                        conn.get_property(false, root, atom_reply.atom, AtomEnum::WINDOW, 0, 1)
                    && let Ok(reply) = cookie.reply()
                    && reply.value32().and_then(|mut v| v.next()).is_some()
                {
                    return true;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn connect(&self) -> (RustConnection, Window) {
        let (conn, screen_num) =
            RustConnection::connect(Some(&self.name)).expect("connect private X11");
        let root = conn.setup().roots[screen_num].root;
        (conn, root)
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        if let Some(mut wm) = self.wm.take() {
            wm.stop();
        }
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
    }
}

struct Fixture {
    dir: PathBuf,
    binary: PathBuf,
}

impl Fixture {
    fn compile(temp: &Path) -> Self {
        let dir = temp.join("fixture-build");
        fs::create_dir_all(&dir).expect("create fixture directory");
        let binary = dir.join("typed-app");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/typed_app.c");
        let flags = Command::new("pkg-config")
            .args(["--cflags", "--libs", "gtk+-3.0"])
            .output()
            .expect("pkg-config gtk+-3.0");
        assert!(
            flags.status.success(),
            "GTK 3 development files are required"
        );
        let flags = String::from_utf8(flags.stdout).expect("UTF-8 flags");
        let status = Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&binary)
            .args(flags.split_whitespace())
            .status()
            .expect("compile typed-app fixture");
        assert!(status.success(), "compile typed-app fixture");
        Self { dir, binary }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("dilo-typed-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn start_app(fixture: &Fixture, display: &str, runtime: &Path, log: &Path, mode: &str) -> Proc {
    let _ = fs::write(log, "");
    let mut command = Command::new(&fixture.binary);
    if !mode.is_empty() {
        command.arg(mode);
    }
    command
        .env("DISPLAY", display)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("GDK_BACKEND", "x11")
        .env("GTK_MODULES", "gail:atk-bridge")
        .env("DILO_TEST_LOG", log)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NO_AT_BRIDGE")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    Proc::spawn(&mut command, "typed-app fixture")
}

fn available(command: &str) -> bool {
    Command::new("sh")
        .args(["-c", "command -v \"$1\" >/dev/null 2>&1", "sh", command])
        .status()
        .is_ok_and(|status| status.success())
}

fn gtk3_available() -> bool {
    Command::new("pkg-config")
        .args(["--exists", "gtk+-3.0"])
        .status()
        .is_ok_and(|status| status.success())
}

fn snapshot_keymap(conn: &RustConnection) -> (u8, Vec<u32>) {
    let setup = conn.setup();
    let reply = conn
        .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)
        .unwrap()
        .reply()
        .unwrap();
    (reply.keysyms_per_keycode, reply.keysyms)
}

fn find_key(conn: &RustConnection, sym: u32) -> (u8, bool) {
    let setup = conn.setup();
    let count = setup.max_keycode - setup.min_keycode + 1;
    let reply = conn
        .get_keyboard_mapping(setup.min_keycode, count)
        .unwrap()
        .reply()
        .unwrap();
    let per = reply.keysyms_per_keycode as usize;
    for keycode in setup.min_keycode..=setup.max_keycode {
        let start = (keycode - setup.min_keycode) as usize * per;
        let row = &reply.keysyms[start..start + per];
        if row.first() == Some(&sym) {
            return (keycode, false);
        }
        if row.get(1) == Some(&sym) {
            return (keycode, true);
        }
    }
    panic!("keysym {sym:#x} not on keyboard");
}

fn fake(conn: &RustConnection, root: Window, kind: u8, detail: u8) {
    conn.xtest_fake_input(kind, detail, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
}

fn tap_keysym(conn: &RustConnection, root: Window, sym: u32) {
    let (code, shift) = find_key(conn, sym);
    let shift_code = find_key(conn, 0xffe1).0;
    if shift {
        fake(conn, root, 2, shift_code);
    }
    fake(conn, root, 2, code);
    fake(conn, root, 3, code);
    if shift {
        fake(conn, root, 3, shift_code);
    }
    thread::sleep(Duration::from_millis(8));
}

fn type_text(conn: &RustConnection, root: Window, text: &str) {
    for ch in text.chars() {
        let sym: u32 = Keysym::from_char(ch).into();
        tap_keysym(conn, root, sym);
    }
}

fn press_hotkey(conn: &RustConnection, root: Window) {
    let super_code = find_key(conn, 0xffeb).0;
    let space_code = find_key(conn, 0x20).0;
    fake(conn, root, 2, super_code);
    thread::sleep(Duration::from_millis(10));
    fake(conn, root, 2, space_code);
    fake(conn, root, 3, space_code);
    thread::sleep(Duration::from_millis(10));
    fake(conn, root, 3, super_code);
    thread::sleep(Duration::from_millis(40));
}

fn active_window(conn: &RustConnection, root: Window) -> Option<Window> {
    let atom = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let reply = conn
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
        .unwrap()
        .reply()
        .unwrap();
    reply.value32().and_then(|mut values| values.next())
}

fn window_pid(conn: &RustConnection, window: Window) -> Option<u32> {
    let atom = conn
        .intern_atom(false, b"_NET_WM_PID")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let reply = conn
        .get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)
        .unwrap()
        .reply()
        .unwrap();
    reply.value32().and_then(|mut values| values.next())
}

fn find_window_by_pid(conn: &RustConnection, root: Window, pid: u32) -> Option<Window> {
    let atom = conn
        .intern_atom(false, b"_NET_CLIENT_LIST")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let reply = conn
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 4096)
        .unwrap()
        .reply()
        .unwrap();
    reply
        .value32()?
        .find(|&window| window_pid(conn, window) == Some(pid))
}

fn activate_window(conn: &RustConnection, root: Window, window: Window) {
    let atom = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let event = ClientMessageEvent::new(32, window, atom, [1, 0, 0, 0, 0]);
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    );
    conn.flush().unwrap();
}

fn wait_active(conn: &RustConnection, root: Window, pid: u32) -> Window {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(window) = find_window_by_pid(conn, root, pid)
            && active_window(conn, root) == Some(window)
        {
            thread::sleep(Duration::from_millis(80));
            return window;
        }
        if let Some(window) = find_window_by_pid(conn, root, pid) {
            activate_window(conn, root, window);
        }
        assert!(
            Instant::now() < deadline,
            "fixture process {pid} did not become the active window"
        );
        thread::sleep(Duration::from_millis(30));
    }
}

fn socket_ready(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Ok(Reply::Ok { result }) = ipc::request_command(path, "para")
            && result == "stopped"
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "dilo run did not answer on its command socket"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn request_in_thread(path: &Path, phrase: &str) -> mpsc::Receiver<io::Result<Reply>> {
    let (tx, rx) = mpsc::channel();
    let path = path.to_path_buf();
    let phrase = phrase.to_owned();
    thread::spawn(move || {
        let _ = tx.send(ipc::request_command(&path, &phrase));
    });
    rx
}

fn ok(path: &Path, phrase: &str) -> String {
    match ipc::request_command(path, phrase) {
        Ok(Reply::Ok { result }) => result,
        Ok(Reply::Error { message }) => panic!("`{phrase}` failed: {message}"),
        Err(error) => panic!("`{phrase}` socket error: {error}"),
    }
}

fn rejected(path: &Path, phrase: &str) -> String {
    match ipc::request_command(path, phrase) {
        Ok(Reply::Error { message }) => message,
        Ok(Reply::Ok { result }) => panic!("`{phrase}` unexpectedly succeeded: {result}"),
        Err(error) => panic!("`{phrase}` socket error: {error}"),
    }
}

fn wait_for_labels(path: &Path, expected: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match ipc::request_command(path, "etiquetas") {
            Ok(Reply::Ok { result }) if result == expected => return result,
            Ok(_) => {
                let _ = ipc::request_command(path, "para");
            }
            Err(_) => {}
        }
        assert!(
            Instant::now() < deadline,
            "labels never became {expected:?}"
        );
        thread::sleep(Duration::from_millis(80));
    }
}

fn read_log(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn button_lines(path: &Path) -> Vec<String> {
    read_log(path)
        .lines()
        .filter(|line| line.starts_with("button "))
        .map(str::to_owned)
        .collect()
}

fn wait_buttons(path: &Path, count: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let lines = button_lines(path);
        if lines.len() >= count {
            return lines;
        }
        assert!(
            Instant::now() < deadline,
            "expected {count} button clicks, saw {}",
            lines.len()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_log_line(path: &Path, prefix: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(line) = read_log(path).lines().find(|line| line.starts_with(prefix)) {
            return line.to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "log line {prefix:?} did not appear"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// Types a key until the target app logs it, proving the keyboard grab is gone.
fn deliver_key(conn: &RustConnection, root: Window, log: &Path, key: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let expected = format!("key {key}");
    loop {
        type_text(conn, root, key);
        thread::sleep(Duration::from_millis(50));
        if read_log(log).lines().any(|line| line == expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "target app never received key {key:?}"
        );
    }
}

fn print_stats(title: &str, stats: &Stats) {
    println!(
        "{title}: n={} median={:.3} ms p95={:.3} ms max={:.3} ms",
        stats.count,
        stats.median.as_secs_f64() * 1000.0,
        stats.p95.as_secs_f64() * 1000.0,
        stats.max.as_secs_f64() * 1000.0
    );
}

fn run_private() {
    let temp_guard = TempRoot::new();
    let temp = temp_guard.0.clone();
    let runtime_dir = temp.join("run");
    let config_dir = temp.join("config");
    let log_path = temp.join("fixture.log");
    let bin_dir = temp.join("bin");
    let chrome_log = temp.join("chrome.log");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake_chrome = bin_dir.join("google-chrome");
    fs::write(
        &fake_chrome,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$DILO_CHROME_LOG\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_chrome, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let display = Display::start().expect("private Xvfb and xfwm4");
    let _ = Command::new("setxkbmap")
        .args(["-layout", "us"])
        .env("DISPLAY", &display.name)
        .env_remove("WAYLAND_DISPLAY")
        .status();
    let fixture = Fixture::compile(&temp);
    let (conn, root) = display.connect();
    let keymap_before = snapshot_keymap(&conn);
    let exe = env!("CARGO_BIN_EXE_dilo");
    let socket_path = ipc::command_socket_path(&runtime_dir);
    let dilo_env = |command: &mut Command| {
        command
            .env("DISPLAY", &display.name)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("PULSE_SERVER", "unix:/nonexistent-dilo-e2e")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin_dir.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("DILO_CHROME_LOG", &chrome_log)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("NO_AT_BRIDGE")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE");
    };

    let mut run_cmd = Command::new(exe);
    run_cmd
        .arg("run")
        .env("XDG_SESSION_TYPE", "x11")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    dilo_env(&mut run_cmd);
    let mut dilo = Proc::spawn(&mut run_cmd, "dilo run");
    socket_ready(&socket_path);

    // Socket permissions and the single-instance check.
    let mode = fs::metadata(&socket_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "command socket must be mode 0600");
    assert!(socket_path.starts_with(&runtime_dir));

    let mut second_cmd = Command::new(exe);
    second_cmd
        .arg("run")
        .env("XDG_SESSION_TYPE", "x11")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    dilo_env(&mut second_cmd);
    let second = second_cmd.output().expect("second dilo run");
    assert!(!second.status.success(), "second dilo run must fail");
    let second_err = String::from_utf8_lossy(&second.stderr);
    assert!(
        second_err.contains("already running"),
        "second dilo run said: {second_err}"
    );

    // The `dilo cmd` command line interface.
    let mut cli_cmd = Command::new(exe);
    cli_cmd.args(["cmd", "para"]);
    dilo_env(&mut cli_cmd);
    let cli = cli_cmd.output().expect("dilo cmd para");
    assert!(cli.status.success(), "dilo cmd para failed");
    assert_eq!(String::from_utf8_lossy(&cli.stdout).trim(), "stopped");
    let mut bad_cmd = Command::new(exe);
    bad_cmd.args(["cmd", "not a command"]);
    dilo_env(&mut bad_cmd);
    let bad = bad_cmd.output().expect("dilo cmd invalid");
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("not a command"));

    // Dilo's own launcher always adds Chrome's accessibility flag.
    assert_eq!(ok(&socket_path, "abre navegador"), "open: ok");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !chrome_log.exists() {
        assert!(
            Instant::now() < deadline,
            "fake google-chrome launcher was not started"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let args = fs::read_to_string(&chrome_log).unwrap();
    assert!(
        args.lines()
            .any(|arg| arg == "--force-renderer-accessibility"),
        "Chrome launch lacked the accessibility flag: {args:?}"
    );
    println!(
        "Chrome launcher arguments: {:?}",
        args.lines().collect::<Vec<_>>()
    );

    // --- Clickable GTK app: labels, clicks, typed box, cancellation ---
    let mut click_app = start_app(&fixture, &display.name, &runtime_dir, &log_path, "");
    let click_window = wait_active(&conn, root, click_app.pid());
    wait_for_labels(&socket_path, "labels: 2");
    assert_eq!(ok(&socket_path, "clic 1"), "clicked");
    let first_click = wait_buttons(&log_path, 1).remove(0);
    assert!(
        first_click == "button Alpha" || first_click == "button Beta",
        "unexpected click log: {first_click}"
    );
    println!("end-to-end labels then clic 1 hit: {first_click}");

    // Labels shown, then para hides them.
    assert_eq!(ok(&socket_path, "etiquetas"), "labels: 2");
    assert_eq!(ok(&socket_path, "para"), "stopped");
    assert_eq!(rejected(&socket_path, "clic 1"), "rejected: unknown label");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(button_lines(&log_path).len(), 1);

    // 50 label runs and 50 clicks, timed.
    let _ = fs::write(&log_path, "");
    let mut label_times = Vec::new();
    let mut click_times = Vec::new();
    let mut hits = 0usize;
    for i in 0..50 {
        let started = Instant::now();
        let labels = ok(&socket_path, "etiquetas");
        label_times.push(started.elapsed());
        assert_eq!(labels, "labels: 2", "run {i}");
        let started = Instant::now();
        let clicked = ok(&socket_path, "clic 1");
        click_times.push(started.elapsed());
        assert_eq!(clicked, "clicked", "click {i}");
        let lines = wait_buttons(&log_path, i + 1);
        if lines[i] == first_click {
            hits += 1;
        }
    }
    let label_stats = Stats::of(label_times).expect("label samples");
    let click_stats = Stats::of(click_times).expect("click samples");
    print_stats("50 label runs", &label_stats);
    print_stats("50 clicks", &click_stats);
    println!("50 clicks: {hits}/50 hit the chosen element");
    assert_eq!(hits, 50, "every click must hit the chosen element");
    assert!(
        label_stats.p95 < Duration::from_millis(200),
        "labels p95 {:.3} ms missed the 200 ms budget",
        label_stats.p95.as_secs_f64() * 1000.0
    );

    // Typed box: `dilo box` opens it without changing the active window.
    let active_before = active_window(&conn, root);
    assert_eq!(active_before, Some(click_window));
    let before = button_lines(&log_path).len();
    let mut box_cmd = Command::new(exe);
    box_cmd.arg("box");
    dilo_env(&mut box_cmd);
    let boxed = box_cmd.output().expect("dilo box");
    assert!(
        boxed.status.success(),
        "dilo box failed: {}",
        String::from_utf8_lossy(&boxed.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&boxed.stdout).trim(), "box: ok");
    thread::sleep(Duration::from_millis(120));
    assert_eq!(active_window(&conn, root), active_before);
    type_text(&conn, root, "etiquetas");
    tap_keysym(&conn, root, 0xff0d);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match ipc::request_command(&socket_path, "clic 1") {
            Ok(Reply::Ok { result }) if result == "clicked" => break,
            _ => {
                assert!(
                    Instant::now() < deadline,
                    "typed box command did not show labels"
                );
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let lines = wait_buttons(&log_path, before + 1);
    assert_eq!(lines[before], first_click);
    assert_eq!(active_window(&conn, root), active_before);
    println!("typed box: `dilo box` typed etiquetas and kept the target window");

    // Super+Space cancels the box; keys go to the target again.
    let _ = fs::write(&log_path, "");
    let mut box_cmd = Command::new(exe);
    box_cmd.arg("box");
    dilo_env(&mut box_cmd);
    assert!(box_cmd.status().expect("dilo box").success());
    thread::sleep(Duration::from_millis(100));
    type_text(&conn, root, "etiquetas");
    thread::sleep(Duration::from_millis(50));
    press_hotkey(&conn, root);
    thread::sleep(Duration::from_millis(150));
    assert_eq!(active_window(&conn, root), active_before);
    assert_eq!(
        rejected(&socket_path, "clic 1"),
        "rejected: unknown label",
        "cancelled box must not run its text"
    );
    assert!(button_lines(&log_path).is_empty());
    deliver_key(&conn, root, &log_path, "x");
    println!("typed box: second Super+Space cancelled and returned keyboard to the target");

    // para while the box is open closes it and releases the keyboard.
    let _ = fs::write(&log_path, "");
    let mut box_cmd = Command::new(exe);
    box_cmd.arg("box");
    dilo_env(&mut box_cmd);
    assert!(box_cmd.status().expect("dilo box").success());
    thread::sleep(Duration::from_millis(100));
    assert_eq!(ok(&socket_path, "para"), "stopped");
    deliver_key(&conn, root, &log_path, "y");
    assert_eq!(active_window(&conn, root), active_before);

    // para while an AT-SPI scan is pending: freeze the app and make its geometry
    // differ so the cache misses and the scan waits for the 120 ms deadline.
    assert_eq!(ok(&socket_path, "etiquetas"), "labels: 2");
    let geometry = conn.get_geometry(click_window).unwrap().reply().unwrap();
    let resized: u16 = if geometry.width == 420 { 421 } else { 420 };
    click_app.signal("-STOP");
    conn.configure_window(
        click_window,
        &ConfigureWindowAux::new().width(u32::from(resized)),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.flush().unwrap();
    thread::sleep(Duration::from_millis(120));
    let first_scan = request_in_thread(&socket_path, "etiquetas");
    thread::sleep(Duration::from_millis(35));
    let second_scan = request_in_thread(&socket_path, "etiquetas");
    thread::sleep(Duration::from_millis(35));
    // Superseding the first scan answers its client promptly instead of leaving
    // it to hit the 15 s client timeout.
    let superseded = first_scan
        .recv_timeout(Duration::from_secs(1))
        .expect("superseded scan client must be answered promptly")
        .expect("socket reply");
    assert_eq!(
        superseded,
        Reply::Error {
            message: "rejected: stale".into()
        }
    );
    assert_eq!(ok(&socket_path, "para"), "stopped");
    let pending = second_scan
        .recv_timeout(Duration::from_secs(1))
        .expect("cancelled scan client must be answered promptly")
        .expect("socket reply");
    assert_eq!(
        pending,
        Reply::Error {
            message: "cancelled".into()
        }
    );
    assert_eq!(rejected(&socket_path, "clic 1"), "rejected: unknown label");
    click_app.signal("-CONT");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(ok(&socket_path, "para"), "stopped");
    println!("para cancelled a pending scan without showing stale labels");
    click_app.stop();

    // --- Grid fallback in an app with no accessible elements ---
    let mut grid_app = start_app(&fixture, &display.name, &runtime_dir, &log_path, "--empty");
    let grid_window = wait_active(&conn, root, grid_app.pid());
    let geometry = conn.get_geometry(grid_window).unwrap().reply().unwrap();
    let (width, height) = (i32::from(geometry.width), i32::from(geometry.height));
    assert_eq!(ok(&socket_path, "etiquetas"), "grid: 48");

    // Grid cells are numbered relative to the window; the logged click is local.
    let mut area = Rect {
        x: 0,
        y: 0,
        width: width as u32,
        height: height as u32,
    };
    let target_x = width / 2 + 13;
    let target_y = height / 2 + 7;
    let mut expected_center = (0, 0);
    for level in 0..3u8 {
        let number = grid::cell_at(area, level, target_x, target_y).expect("target inside area");
        let cell = grid::cells(area, level)
            .into_iter()
            .find(|cell| cell.number == number)
            .expect("cell number");
        let reply = ok(&socket_path, &format!("clic {number}"));
        if level < 2 {
            let expected = if level == 0 {
                "zoomed: 12"
            } else {
                "zoomed: 9"
            };
            assert_eq!(reply, expected, "grid level {level}");
            area = cell.rect;
        } else {
            assert_eq!(reply, "clicked", "grid level 2");
            expected_center = cell.rect.center();
        }
    }
    let click_line = wait_log_line(&log_path, "click ");
    let click_parts: Vec<&str> = click_line.split_whitespace().collect();
    assert_eq!(click_parts.len(), 6, "click line: {click_line}");
    let local_x: i32 = click_parts[1].parse().expect("local x");
    let local_y: i32 = click_parts[2].parse().expect("local y");
    assert!(
        (local_x - expected_center.0).abs() <= 1 && (local_y - expected_center.1).abs() <= 1,
        "grid click at ({local_x}, {local_y}) missed cell center {expected_center:?} ({click_line})"
    );
    println!("grid path: 48 -> 12 -> 9 -> click at {expected_center:?}");

    // para clears grid labels between zoom levels.
    assert_eq!(ok(&socket_path, "etiquetas"), "grid: 48");
    assert!(ok(&socket_path, "clic 1").starts_with("zoomed: "));
    assert_eq!(ok(&socket_path, "para"), "stopped");
    assert_eq!(rejected(&socket_path, "clic 1"), "rejected: unknown label");
    grid_app.stop();

    // Terminals show a short notice instead of a grid.
    let mut terminal_app = start_app(
        &fixture,
        &display.name,
        &runtime_dir,
        &log_path,
        "--terminal",
    );
    wait_active(&conn, root, terminal_app.pid());
    wait_log_line(&log_path, "origin");
    assert_eq!(ok(&socket_path, "etiquetas"), "notice: terminal");
    assert_eq!(rejected(&socket_path, "clic 1"), "rejected: unknown label");
    println!("terminal notice shown instead of a grid");

    // SIGTERM exits cleanly, restores the keyboard map and removes the socket.
    assert_eq!(ok(&socket_path, "escribe ñ"), "type: ok");
    let pid = dilo.pid();
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("kill -TERM");
    assert!(status.success());
    let exit = dilo
        .wait_timeout(Duration::from_secs(5))
        .expect("dilo run did not exit on SIGTERM");
    assert!(
        exit.success(),
        "dilo run should exit cleanly on SIGTERM, got {exit:?}"
    );
    let mut stderr = String::new();
    if let Some(mut pipe) = dilo.child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert!(
        stderr.contains("Visible:"),
        "metrics report missing Visible step: {stderr}"
    );
    println!("metrics report on SIGTERM:\n{stderr}");
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        snapshot_keymap(&conn),
        keymap_before,
        "keyboard map was not restored on SIGTERM"
    );
    assert!(!socket_path.exists(), "command socket was not removed");
    println!("SIGTERM: clean exit, keyboard map restored, socket removed");

    terminal_app.stop();
}
