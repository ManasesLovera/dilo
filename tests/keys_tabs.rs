//! End-to-end M3 acceptance tests on a private Xvfb + xfwm4 session.
//!
//! A simple GTK text window and xterm receive real XTEST input from Dilo; herdr is a
//! fake executable placed first in PATH. Skips cleanly when Xvfb, xfwm4,
//! dbus-run-session, cc, setxkbmap, xterm, pkg-config or GTK 3 development files are
//! unavailable. Never touches the ambient display, the microphone or the real herdr.

use std::{
    fs,
    io::{self, BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use dilo::ipc::{self, Reply};
use x11rb::{
    connection::Connection as _,
    protocol::{Event, xproto::*, xtest::ConnectionExt as _},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

#[path = "common/fake_herdr.rs"]
mod fake_herdr;
use fake_herdr::FakeHerdr;

const PRIVATE_ENV: &str = "DILO_KEYS_TABS_PRIVATE";
const TEST_NAME: &str = "keys_tabs_end_to_end";

const SHIFT: u32 = 1;
const CONTROL: u32 = 4;
const MOD1: u32 = 8;

const SPANISH_200: &str = concat!(
    "¡Hola! ¿Cómo estás hoy? El niño pequeño comió piñón, azúcar y café ",
    "caliente mientras veía el pingüino en la montaña. Mañana iremos a la ",
    "reunión rápida con más información útil para todos en el país. ¡Éxito!"
);

#[test]
fn keys_tabs_end_to_end() {
    let prerequisites = [
        "Xvfb",
        "xfwm4",
        "dbus-run-session",
        "cc",
        "setxkbmap",
        "xterm",
        "pkg-config",
    ]
    .into_iter()
    .find(|tool| !available(tool));
    if let Some(tool) = prerequisites {
        eprintln!("SKIP {TEST_NAME}: {tool} is not available");
        return;
    }
    if !gtk3_available() {
        eprintln!("SKIP {TEST_NAME}: GTK 3 development files are required");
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

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let base = if Path::new("/var/tmp").is_dir() {
            PathBuf::from("/var/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!("dilo-keys-e2e-{}", std::process::id()));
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
                "1280x800x24",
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

fn compile_text_app(temp: &Path) -> PathBuf {
    let binary = temp.join("text-app");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/text_app.c");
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
        .expect("compile text-app fixture");
    assert!(status.success(), "compile text-app fixture");
    binary
}

fn compile_tty_capture(temp: &Path) -> PathBuf {
    let binary = temp.join("tty-capture");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tty_capture.c");
    let status = Command::new("cc")
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .status()
        .expect("compile tty-capture fixture");
    assert!(status.success(), "compile tty-capture fixture");
    binary
}

fn start_text_app(binary: &Path, display: &str, runtime: &Path, log: &Path, class: &str) -> Proc {
    let _ = fs::write(log, "");
    let mut command = Command::new(binary);
    command
        .args(["--class", class])
        .env("DISPLAY", display)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("GDK_BACKEND", "x11")
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .env("DILO_TEST_LOG", log)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NO_AT_BRIDGE")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    Proc::spawn(&mut command, "text-app fixture")
}

#[allow(clippy::too_many_arguments)]
fn start_xterm(
    display: &str,
    runtime: &Path,
    home: &Path,
    path_env: &str,
    tty_helper: Option<&Path>,
    tty_log: Option<&Path>,
    program: &[&str],
) -> Proc {
    let mut command = Command::new("xterm");
    command.args(["-geometry", "90x24+40+40", "-title", "DiloTerm", "-e"]);
    command.args(program);
    command
        .env("DISPLAY", display)
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("PATH", path_env)
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .env("XENVIRONMENT", "/dev/null")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("SESSION_MANAGER")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(helper) = tty_helper {
        command.env("DILO_TTY_HELPER", helper);
    }
    if let Some(log) = tty_log {
        let _ = fs::write(log, "");
        command.env("DILO_TTY_LOG", log);
    }
    Proc::spawn(&mut command, "xterm")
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
        .ok()?
        .reply()
        .ok()?;
    reply.value32().and_then(|mut values| values.next())
}

fn client_list(conn: &RustConnection, root: Window) -> Vec<Window> {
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
    reply.value32().map_or_else(Vec::new, Iterator::collect)
}

fn find_window_by_pid(conn: &RustConnection, root: Window, pid: u32) -> Option<Window> {
    client_list(conn, root)
        .into_iter()
        .find(|&window| window_pid(conn, window) == Some(pid))
}

fn window_title(conn: &RustConnection, window: Window) -> String {
    let atom = conn
        .intern_atom(false, b"WM_NAME")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.get_property(false, window, atom, AtomEnum::STRING, 0, 1024)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map_or_else(String::new, |reply| {
            String::from_utf8_lossy(&reply.value).into_owned()
        })
}

fn find_window_by_title(conn: &RustConnection, root: Window, title: &str) -> Option<Window> {
    client_list(conn, root)
        .into_iter()
        .find(|&window| window_title(conn, window) == title)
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
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(window) = find_window_by_pid(conn, root, pid)
            && active_window(conn, root) == Some(window)
        {
            thread::sleep(Duration::from_millis(100));
            return window;
        }
        if let Some(window) = find_window_by_pid(conn, root, pid) {
            activate_window(conn, root, window);
        }
        assert!(
            Instant::now() < deadline,
            "process {pid} did not become the active window"
        );
        thread::sleep(Duration::from_millis(30));
    }
}

fn wait_xterm_active(conn: &RustConnection, root: Window, pid: u32) -> Window {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let found = find_window_by_pid(conn, root, pid)
            .or_else(|| find_window_by_title(conn, root, "DiloTerm"));
        if let Some(window) = found {
            if active_window(conn, root) == Some(window) {
                thread::sleep(Duration::from_millis(100));
                return window;
            }
            activate_window(conn, root, window);
        }
        if Instant::now() >= deadline {
            let windows: Vec<(u32, Option<u32>, String)> = client_list(conn, root)
                .into_iter()
                .map(|w| (w, window_pid(conn, w), window_title(conn, w)))
                .collect();
            let alive = Path::new(&format!("/proc/{pid}")).exists();
            panic!(
                "xterm {pid} did not become the active window (alive={alive}, active={:?}, windows={windows:?})",
                active_window(conn, root)
            );
        }
        thread::sleep(Duration::from_millis(30));
    }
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

fn fake_key(conn: &RustConnection, root: Window, kind: u8, detail: u8) {
    conn.xtest_fake_input(kind, detail, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
}

fn press_hotkey(conn: &RustConnection, root: Window) {
    let super_code = find_key(conn, 0xffeb).0;
    let space_code = find_key(conn, 0x20).0;
    fake_key(conn, root, 2, super_code);
    thread::sleep(Duration::from_millis(10));
    fake_key(conn, root, 2, space_code);
    fake_key(conn, root, 3, space_code);
    thread::sleep(Duration::from_millis(10));
    fake_key(conn, root, 3, super_code);
    thread::sleep(Duration::from_millis(40));
}

fn wait_window_active(conn: &RustConnection, root: Window, window: Window) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if active_window(conn, root) == Some(window) {
            thread::sleep(Duration::from_millis(80));
            return;
        }
        activate_window(conn, root, window);
        assert!(
            Instant::now() < deadline,
            "window {window} did not become active"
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

fn ok(path: &Path, phrase: &str) -> String {
    match ipc::request_command(path, phrase) {
        Ok(Reply::Ok { result }) => result,
        Ok(Reply::Error { message }) => panic!("`{phrase}` failed: {message}"),
        Err(error) => panic!("`{phrase}` socket error: {error}"),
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

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn clear_file(path: &Path) {
    let _ = fs::write(path, "");
}

fn wait_log_prefix(path: &Path, prefix: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(line) = lines(path)
            .into_iter()
            .find(|line| line.starts_with(prefix))
        {
            return line;
        }
        assert!(
            Instant::now() < deadline,
            "log line {prefix:?} did not appear in {}: {:?}",
            path.display(),
            lines(path)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_log_line(path: &Path, exact: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if lines(path).iter().any(|line| line == exact) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "log line {exact:?} did not appear in {}: {:?}",
            path.display(),
            lines(path)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn decode_hex(hex: &str) -> String {
    let bytes: Vec<u8> = hex
        .as_bytes()
        .chunks(2)
        .filter_map(|pair| {
            let text = std::str::from_utf8(pair).ok()?;
            u8::from_str_radix(text, 16).ok()
        })
        .collect();
    String::from_utf8(bytes).unwrap_or_else(|error| panic!("invalid UTF-8 in log: {error}"))
}

fn buffer_now(log: &Path) -> String {
    lines(log)
        .into_iter()
        .rev()
        .find_map(|line| {
            let rest = line.strip_prefix("buffer ")?;
            let (_, hex) = rest.split_once(' ')?;
            Some(decode_hex(hex))
        })
        .unwrap_or_default()
}

fn wait_buffer(log: &Path, expected: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let got = buffer_now(log);
        if got == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "buffer was {got:?}, expected {expected:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_buffer_change(log: &Path, previous: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let got = buffer_now(log);
        if got != previous {
            return got;
        }
        assert!(
            Instant::now() < deadline,
            "buffer did not change from {previous:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_buffer_stable(log: &Path, quiet: Duration, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut last = buffer_now(log);
    let mut stable_since = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(25));
        let current = buffer_now(log);
        if current != last {
            last = current;
            stable_since = Instant::now();
        } else if stable_since.elapsed() >= quiet {
            return last;
        }
        assert!(
            Instant::now() < deadline,
            "buffer never became stable: {} chars",
            last.chars().count()
        );
    }
}

fn wait_buffer_len_gt(log: &Path, len: usize, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let got = buffer_now(log);
        if got.chars().count() > len {
            return got;
        }
        assert!(
            Instant::now() < deadline,
            "buffer never grew past {len} chars: {got:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn key_events(log: &Path) -> Vec<(String, u32)> {
    lines(log)
        .into_iter()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            if parts.next()? != "key" {
                return None;
            }
            let name = parts.next()?.to_owned();
            let state = parts.next()?.parse().ok()?;
            Some((name, state))
        })
        .collect()
}

fn matching_keys(log: &Path, name: &str, mask: u32) -> usize {
    key_events(log)
        .iter()
        .filter(|(got, state)| got.eq_ignore_ascii_case(name) && (state & 0x0d) == mask)
        .count()
}

fn wait_key(log: &Path, name: &str, mask: u32, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if matching_keys(log, name, mask) >= count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "key {name:?} with modifiers {mask} x{count} did not reach the fixture; keys: {:?}",
            key_events(log)
        );
        thread::sleep(Duration::from_millis(15));
    }
}

fn check_key_command(socket: &Path, log: &Path, phrase: &str, key: &str, mask: u32) {
    let before = matching_keys(log, key, mask);
    assert_eq!(ok(socket, phrase), "key: ok", "command {phrase:?}");
    wait_key(log, key, mask, before + 1);
}

fn tty_bytes(log: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for line in lines(log) {
        if let Some(rest) = line.strip_prefix("bytes") {
            for token in rest.split_whitespace() {
                if let Ok(byte) = u8::from_str_radix(token, 16) {
                    out.push(byte);
                }
            }
        }
    }
    out
}

fn wait_tty_bytes_one_of(log: &Path, expected: &[&[u8]], timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    loop {
        let got = tty_bytes(log);
        if expected.contains(&got.as_slice()) {
            return got;
        }
        let wanted: Vec<String> = expected.iter().map(|want| format!("{want:02x?}")).collect();
        assert!(
            Instant::now() < deadline,
            "tty bytes were {got:02x?}, expected one of {wanted:?}"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

fn wait_tty_bytes(log: &Path, expected: &[u8], timeout: Duration) {
    wait_tty_bytes_one_of(log, &[expected], timeout);
}

fn tty_ready(log: &Path) {
    wait_log_line(log, "ready", Duration::from_secs(5));
}

fn check_xterm_key(socket: &Path, tty_log: &Path, phrase: &str, reply: &str, expected: &[u8]) {
    clear_file(tty_log);
    assert_eq!(ok(socket, phrase), reply, "command {phrase:?}");
    wait_tty_bytes(tty_log, expected, Duration::from_secs(3));
}

fn run_private() {
    let temp_guard = TempRoot::new();
    let temp = temp_guard.0.clone();
    let runtime_dir = temp.join("run");
    let config_dir = temp.join("config");
    let home_dir = temp.join("home");
    let bin_dir = temp.join("bin");
    let dilo_stderr = temp.join("dilo.stderr");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(config_dir.join("dilo")).unwrap();
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::write(
        config_dir.join("dilo/config.toml"),
        "[keys.DiloAlt]\n\
         delete_word = \"ctrl+alt+w\"\n\
         next_tab = \"alt+Right\"\n\
         previous_tab = \"alt+Left\"\n\
         close_tab = \"ctrl+alt+q\"\n",
    )
    .unwrap();

    let text_bin = compile_text_app(&temp);
    let tty_bin = compile_tty_capture(&temp);

    let fake = FakeHerdr::new(
        &bin_dir,
        &[
            ("w1", "w1:t1", 1, false),
            ("w1", "w1:t2", 2, true),
            ("w1", "w1:t3", 3, false),
            ("w2", "w2:t1", 1, false),
            ("w2", "w2:t2", 2, false),
        ],
    );

    let display = Display::start().expect("private Xvfb and xfwm4");
    let _ = Command::new("setxkbmap")
        .args(["-layout", "us"])
        .env("DISPLAY", &display.name)
        .env_remove("WAYLAND_DISPLAY")
        .status();
    let (conn, root) = display.connect();
    let keymap_before = snapshot_keymap(&conn);
    let exe = env!("CARGO_BIN_EXE_dilo");
    let socket_path = ipc::command_socket_path(&runtime_dir);

    let dilo_env = |command: &mut Command| {
        command
            .env("DISPLAY", &display.name)
            .env("HOME", &home_dir)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("PULSE_SERVER", "unix:/nonexistent-dilo-keys-e2e")
            .env("LANG", "C.UTF-8")
            .env("LC_ALL", "C.UTF-8")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin_dir.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("NO_AT_BRIDGE")
            .env_remove("AT_SPI_BRIDGE")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE");
    };
    let stderr_file = fs::File::create(&dilo_stderr).unwrap();
    let mut run_cmd = Command::new(exe);
    run_cmd
        .arg("run")
        .env("XDG_SESSION_TYPE", "x11")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));
    dilo_env(&mut run_cmd);
    let mut dilo = Proc::spawn(&mut run_cmd, "dilo run");
    socket_ready(&socket_path);

    // --- 1. Keys in the simple text window, both languages -----------------
    let keys_log = temp.join("keys.log");
    let mut keys_app = start_text_app(
        &text_bin,
        &display.name,
        &runtime_dir,
        &keys_log,
        "DiloText",
    );
    let _keys_window = wait_active(&conn, root, keys_app.pid());
    wait_log_prefix(&keys_log, "ready ", Duration::from_secs(5));
    for (phrase, key, mask) in [
        ("enter", "Return", 0),
        ("tab", "Tab", 0),
        ("escape", "Escape", 0),
        ("flecha arriba", "Up", 0),
        ("flecha abajo", "Down", 0),
        ("arrow up", "Up", 0),
        ("arrow down", "Down", 0),
        ("control c", "c", CONTROL),
    ] {
        check_key_command(&socket_path, &keys_log, phrase, key, mask);
    }
    assert_eq!(ok(&socket_path, "para"), "stopped");
    keys_app.stop();
    println!("keys: enter/tab/escape/arrows/control c in both languages reached the text window");

    // --- 2. Typing, line breaks, focus change, para ------------------------
    let typing_log = temp.join("typing.log");
    let mut typing_app = start_text_app(
        &text_bin,
        &display.name,
        &runtime_dir,
        &typing_log,
        "DiloText",
    );
    let _typing_window = wait_active(&conn, root, typing_app.pid());
    wait_log_prefix(&typing_log, "ready ", Duration::from_secs(5));
    assert!(SPANISH_200.chars().count() >= 200);
    assert_eq!(
        ok(&socket_path, &format!("escribe {SPANISH_200}")),
        "type: ok"
    );
    wait_buffer(&typing_log, SPANISH_200, Duration::from_secs(4));
    let english = "hello world, this is typed in English.";
    assert_eq!(ok(&socket_path, &format!("type {english}")), "type: ok");
    let mut expected = format!("{SPANISH_200}{english}");
    wait_buffer(&typing_log, &expected, Duration::from_secs(4));
    // A line break in the recognized text is typed as a space, never as Enter.
    assert_eq!(ok(&socket_path, "escribe hola\nmundo"), "type: ok");
    expected.push_str("hola mundo");
    wait_buffer(&typing_log, &expected, Duration::from_secs(4));
    assert_eq!(ok(&socket_path, "type hello\r\nworld"), "type: ok");
    // Both control characters become spaces; neither presses Enter.
    expected.push_str("hello  world");
    wait_buffer(&typing_log, &expected, Duration::from_secs(4));
    assert_eq!(
        matching_keys(&typing_log, "Return", 0),
        0,
        "typing must never press Enter"
    );
    assert!(!buffer_now(&typing_log).contains('\n'));
    println!("typing: 200-char Spanish and English exact; line breaks never pressed Enter");

    // Focus change stops a long text mid-way.
    let other_log = temp.join("other.log");
    let mut other_app = start_text_app(
        &text_bin,
        &display.name,
        &runtime_dir,
        &other_log,
        "DiloText",
    );
    let other_window = wait_active(&conn, root, other_app.pid());
    let first_window = wait_active(&conn, root, typing_app.pid());
    let before_focus = buffer_now(&typing_log);
    let long_focus = "a".repeat(2500);
    let focus_reply = request_in_thread(&socket_path, &format!("escribe {long_focus}"));
    let grown = wait_buffer_len_gt(
        &typing_log,
        before_focus.chars().count() + 20,
        Duration::from_secs(4),
    );
    assert!(grown.chars().count() < before_focus.chars().count() + long_focus.chars().count());
    wait_window_active(&conn, root, other_window);
    let reply = focus_reply
        .recv_timeout(Duration::from_secs(4))
        .expect("focus change typing reply");
    assert!(
        matches!(&reply, Ok(Reply::Error { message }) if message == "cancelled"),
        "unexpected focus change reply: {reply:?}"
    );
    // Keys already handed to the X server may still drain through GTK's queue.
    let after_focus = wait_buffer_stable(
        &typing_log,
        Duration::from_millis(250),
        Duration::from_secs(4),
    );
    assert!(
        after_focus.chars().count() < before_focus.chars().count() + long_focus.chars().count(),
        "focus change did not stop typing in time"
    );
    // At most one key already between the focus check and XTEST may land elsewhere.
    let leaked = buffer_now(&other_log);
    assert!(
        leaked.chars().count() <= 1,
        "focus change leaked more than one in-flight key: {leaked:?}"
    );
    assert_eq!(ok(&socket_path, "para"), "stopped");
    println!("focus change: typing stopped; at most one in-flight key reached the other window");

    // para stops a long text within 100 ms.
    wait_window_active(&conn, root, first_window);
    let before_para = buffer_now(&typing_log);
    let long_para = "b".repeat(3000);
    let para_reply = request_in_thread(&socket_path, &format!("escribe {long_para}"));
    wait_buffer_len_gt(
        &typing_log,
        before_para.chars().count() + 20,
        Duration::from_secs(4),
    );
    assert_eq!(ok(&socket_path, "para"), "stopped");
    let reply = para_reply
        .recv_timeout(Duration::from_secs(2))
        .expect("para typing reply");
    assert!(
        matches!(&reply, Ok(Reply::Error { message }) if message == "cancelled"),
        "unexpected para reply: {reply:?}"
    );
    let stopped = wait_buffer_stable(
        &typing_log,
        Duration::from_millis(200),
        Duration::from_secs(4),
    );
    assert!(
        stopped.chars().count() < before_para.chars().count() + long_para.chars().count(),
        "para did not stop the long text"
    );
    // The English stop command cancels long typing the same way.
    let before_stop = buffer_now(&typing_log);
    let long_stop = "d".repeat(3000);
    let stop_reply = request_in_thread(&socket_path, &format!("type {long_stop}"));
    wait_buffer_len_gt(
        &typing_log,
        before_stop.chars().count() + 20,
        Duration::from_secs(4),
    );
    assert_eq!(ok(&socket_path, "stop"), "stopped");
    let reply = stop_reply
        .recv_timeout(Duration::from_secs(2))
        .expect("stop typing reply");
    assert!(
        matches!(&reply, Ok(Reply::Error { message }) if message == "cancelled"),
        "unexpected stop reply: {reply:?}"
    );
    let stopped = wait_buffer_stable(
        &typing_log,
        Duration::from_millis(200),
        Duration::from_secs(4),
    );
    assert!(
        stopped.chars().count() < before_stop.chars().count() + long_stop.chars().count(),
        "stop did not stop the long text"
    );
    println!("para/stop: long typing was cancelled and stopped");
    typing_app.stop();
    other_app.stop();

    // --- 3. Word deletion and tab keys in desktop and terminal windows ----
    let word_log = temp.join("word.log");
    let mut word_app = start_text_app(
        &text_bin,
        &display.name,
        &runtime_dir,
        &word_log,
        "DiloText",
    );
    let _word_window = wait_active(&conn, root, word_app.pid());
    wait_log_prefix(&word_log, "ready ", Duration::from_secs(5));
    assert_eq!(ok(&socket_path, "escribe uno dos tres"), "type: ok");
    wait_buffer(&word_log, "uno dos tres", Duration::from_secs(3));
    let before = matching_keys(&word_log, "BackSpace", CONTROL);
    assert_eq!(ok(&socket_path, "borra"), "delete: ok");
    wait_key(&word_log, "BackSpace", CONTROL, before + 1);
    let after_borra = wait_buffer_change(&word_log, "uno dos tres", Duration::from_secs(3));
    assert_eq!(
        after_borra.trim_end(),
        "uno dos",
        "borra must remove exactly one word, got {after_borra:?}"
    );
    assert_eq!(ok(&socket_path, "type cuatro"), "type: ok");
    let after_type = format!("{after_borra}cuatro");
    wait_buffer(&word_log, &after_type, Duration::from_secs(3));
    let before = matching_keys(&word_log, "BackSpace", CONTROL);
    assert_eq!(ok(&socket_path, "delete"), "delete: ok");
    wait_key(&word_log, "BackSpace", CONTROL, before + 1);
    let after_delete = wait_buffer_change(&word_log, &after_type, Duration::from_secs(3));
    assert_eq!(
        after_delete.trim_end(),
        "uno dos",
        "delete must remove exactly one word, got {after_delete:?}"
    );
    assert!(!after_delete.contains("cuatro"));

    // Desktop tab keys, run at once without confirmation.
    fake.clear_calls();
    for (phrase, key, mask) in [
        ("siguiente pestaña", "Page_Down", CONTROL),
        ("pestaña anterior", "Page_Up", CONTROL),
        ("cierra pestaña", "w", CONTROL),
        ("next tab", "Page_Down", CONTROL),
        ("previous tab", "Page_Up", CONTROL),
        ("close tab", "w", CONTROL),
    ] {
        let before = matching_keys(&word_log, key, mask);
        assert_eq!(ok(&socket_path, phrase), "tab: ok", "command {phrase:?}");
        wait_key(&word_log, key, mask, before + 1);
    }
    assert!(
        fake.calls().is_empty(),
        "a desktop window must never reach herdr: {:?}",
        fake.calls()
    );
    word_app.stop();
    println!("delete-word and tabs: desktop Ctrl+Backspace, Ctrl+Page_Down/Up, Ctrl+W");

    // Per-app key map overrides from the config file.
    let alt_log = temp.join("alt.log");
    let mut alt_app = start_text_app(&text_bin, &display.name, &runtime_dir, &alt_log, "DiloAlt");
    let _alt_window = wait_active(&conn, root, alt_app.pid());
    wait_log_prefix(&alt_log, "ready ", Duration::from_secs(5));
    for (phrase, key, mask) in [
        ("borra", "w", CONTROL | MOD1),
        ("delete", "w", CONTROL | MOD1),
        ("siguiente pestaña", "Right", MOD1),
        ("next tab", "Right", MOD1),
        ("pestaña anterior", "Left", MOD1),
        ("previous tab", "Left", MOD1),
        ("cierra pestaña", "q", CONTROL | MOD1),
        ("close tab", "q", CONTROL | MOD1),
    ] {
        let before = matching_keys(&alt_log, key, mask);
        let expected = if phrase.contains("borra") || phrase.contains("delete") {
            "delete: ok"
        } else {
            "tab: ok"
        };
        assert_eq!(ok(&socket_path, phrase), expected, "command {phrase:?}");
        wait_key(&alt_log, key, mask, before + 1);
    }
    assert_eq!(
        matching_keys(&alt_log, "BackSpace", CONTROL),
        0,
        "the per-app override must replace Ctrl+Backspace"
    );
    alt_app.stop();
    println!("key map: per-app config overrode delete-word and tab keys in both languages");

    // Terminal window class without herdr: terminal defaults.
    let pty_log = temp.join("pty.log");
    let mut pty_app = start_text_app(&text_bin, &display.name, &runtime_dir, &pty_log, "Ptyxis");
    let _pty_window = wait_active(&conn, root, pty_app.pid());
    wait_log_prefix(&pty_log, "ready ", Duration::from_secs(5));
    fake.clear_calls();
    for (phrase, key, mask) in [
        ("borra", "w", CONTROL),
        ("delete", "w", CONTROL),
        ("siguiente pestaña", "Page_Down", CONTROL),
        ("next tab", "Page_Down", CONTROL),
        ("pestaña anterior", "Page_Up", CONTROL),
        ("previous tab", "Page_Up", CONTROL),
        ("cierra pestaña", "w", CONTROL | SHIFT),
        ("close tab", "w", CONTROL | SHIFT),
    ] {
        let before = matching_keys(&pty_log, key, mask);
        let expected = if phrase.contains("borra") || phrase.contains("delete") {
            "delete: ok"
        } else {
            "tab: ok"
        };
        assert_eq!(ok(&socket_path, phrase), expected, "command {phrase:?}");
        wait_key(&pty_log, key, mask, before + 1);
    }
    assert!(
        fake.calls().is_empty(),
        "a Ptyxis terminal without herdr must use keys: {:?}",
        fake.calls()
    );
    pty_app.stop();
    println!("terminal class: Ctrl+W delete-word and Ptyxis tab keys, herdr untouched");

    // --- 4. Real xterm terminal emulator without herdr ---------------------
    let tty_log = temp.join("tty.log");
    let mut xterm = start_xterm(
        &display.name,
        &runtime_dir,
        &home_dir,
        &fake.path_env(),
        None,
        Some(&tty_log),
        &[tty_bin.to_str().expect("tty path")],
    );
    let _xterm_window = wait_xterm_active(&conn, root, xterm.pid());
    tty_ready(&tty_log);
    clear_file(&tty_log);
    assert_eq!(ok(&socket_path, "escribe hola mundo"), "type: ok");
    wait_tty_bytes(&tty_log, b"hola mundo", Duration::from_secs(4));
    assert!(
        !tty_bytes(&tty_log).contains(&0x0d),
        "typing in xterm must never press Enter"
    );
    clear_file(&tty_log);
    assert_eq!(ok(&socket_path, "type a\nb"), "type: ok");
    wait_tty_bytes(&tty_log, b"a b", Duration::from_secs(4));
    assert!(!tty_bytes(&tty_log).contains(&0x0d));
    check_xterm_key(&socket_path, &tty_log, "enter", "key: ok", b"\r");
    check_xterm_key(&socket_path, &tty_log, "tab", "key: ok", b"\t");
    check_xterm_key(&socket_path, &tty_log, "escape", "key: ok", b"\x1b");
    check_xterm_key(&socket_path, &tty_log, "control c", "key: ok", b"\x03");
    check_xterm_key(
        &socket_path,
        &tty_log,
        "flecha arriba",
        "key: ok",
        b"\x1b[A",
    );
    check_xterm_key(&socket_path, &tty_log, "flecha abajo", "key: ok", b"\x1b[B");
    check_xterm_key(&socket_path, &tty_log, "arrow up", "key: ok", b"\x1b[A");
    check_xterm_key(&socket_path, &tty_log, "arrow down", "key: ok", b"\x1b[B");
    check_xterm_key(&socket_path, &tty_log, "borra", "delete: ok", b"\x17");
    check_xterm_key(&socket_path, &tty_log, "delete", "delete: ok", b"\x17");
    // Tab commands without herdr in the terminal must use keys, not herdr.
    fake.clear_calls();
    clear_file(&tty_log);
    assert_eq!(ok(&socket_path, "siguiente pestaña"), "tab: ok");
    assert_eq!(ok(&socket_path, "close tab"), "tab: ok");
    assert!(
        fake.calls().is_empty(),
        "plain xterm must not reach herdr: {:?}",
        fake.calls()
    );
    xterm.stop();
    println!("xterm: typed text, keys, Ctrl+W delete-word; no herdr calls without herdr");

    // --- 5. Herdr active in xterm: tab commands control herdr --------------
    let herdr_tty = temp.join("herdr-tty.log");
    let mut herdr_term = start_xterm(
        &display.name,
        &runtime_dir,
        &home_dir,
        &fake.path_env(),
        Some(&tty_bin),
        Some(&herdr_tty),
        &["herdr"],
    );
    let _herdr_window = wait_xterm_active(&conn, root, herdr_term.pid());
    tty_ready(&herdr_tty);
    wait_log_prefix(&fake.dir.join("tui"), "tui ", Duration::from_secs(5));
    assert_eq!(fake.focus().as_deref(), Some("w1:t2"));
    let tty_before = tty_bytes(&herdr_tty);
    fake.clear_calls();

    let run_herdr_command = |phrase: &str| -> String {
        let expected = match phrase {
            "siguiente pestaña" => "w1:t3",
            "next tab" => "w1:t1",
            "pestaña anterior" => "w1:t3",
            "previous tab" => "w1:t2",
            _ => "",
        };
        let reply = ok(&socket_path, phrase);
        assert_eq!(reply, "tab: ok", "command {phrase:?}");
        if !expected.is_empty() {
            assert_eq!(
                fake.focus().as_deref(),
                Some(expected),
                "command {phrase:?}"
            );
        }
        reply
    };
    assert_eq!(run_herdr_command("siguiente pestaña"), "tab: ok");
    assert_eq!(fake.calls(), ["tab list", "tab focus w1:t3"]);
    fake.clear_calls();
    assert_eq!(run_herdr_command("next tab"), "tab: ok");
    assert_eq!(fake.calls(), ["tab list", "tab focus w1:t1"]);
    fake.clear_calls();
    assert_eq!(run_herdr_command("pestaña anterior"), "tab: ok");
    assert_eq!(fake.calls(), ["tab list", "tab focus w1:t3"]);
    fake.clear_calls();
    assert_eq!(run_herdr_command("previous tab"), "tab: ok");
    assert_eq!(fake.calls(), ["tab list", "tab focus w1:t2"]);

    // Closing acts at once on the focused tab only, in both languages.
    fake.clear_calls();
    assert_eq!(ok(&socket_path, "cierra pestaña"), "tab: ok");
    assert_eq!(fake.calls(), ["tab list", "tab close w1:t2"]);
    assert!(!fake.state().contains("w1:t2"));
    assert_eq!(fake.focus().as_deref(), Some("w1:t1"));
    fake.clear_calls();
    assert_eq!(ok(&socket_path, "close tab"), "tab: ok");
    assert_eq!(fake.calls(), ["tab list", "tab close w1:t1"]);
    assert!(!fake.state().contains("w1:t1"));
    assert_eq!(fake.focus().as_deref(), Some("w1:t3"));
    assert!(fake.state().contains("w2 w2:t1 1 0"));
    assert!(fake.state().contains("w2 w2:t2 2 0"));
    assert_eq!(
        tty_bytes(&herdr_tty),
        tty_before,
        "herdr tab commands must not send keys into the terminal"
    );
    println!("herdr: next/previous/close in both languages stay in workspace and wrap");

    // A failing herdr shows a notice and touches nothing.
    fake.set_fail(Some("tab list"));
    fake.clear_calls();
    let state_before = fake.state();
    assert_eq!(
        ok(&socket_path, "siguiente pestaña"),
        "notice: herdr failed"
    );
    assert_eq!(fake.calls(), ["tab list"]);
    assert_eq!(fake.state(), state_before);
    assert!(tty_bytes(&herdr_tty).is_empty());
    fake.set_fail(None);
    fake.clear_calls();

    // A hung herdr is killed after the timeout and shows a notice.
    fake.set_hang(true);
    fake.clear_sleepers();
    let hung_started = Instant::now();
    let hung_reply = request_in_thread(&socket_path, "cierra pestaña");
    let hung = hung_reply
        .recv_timeout(Duration::from_secs(5))
        .expect("hung herdr reply");
    let hung_elapsed = hung_started.elapsed();
    assert!(
        matches!(&hung, Ok(Reply::Ok { result }) if result == "notice: herdr failed"),
        "unexpected hung herdr reply: {hung:?}"
    );
    assert!(
        hung_elapsed >= Duration::from_millis(1200) && hung_elapsed < Duration::from_secs(5),
        "hung herdr took {hung_elapsed:?}"
    );
    assert_eq!(
        fake.state(),
        state_before,
        "hung herdr must not close a tab"
    );
    let sleepers = fake.sleeper_pids();
    assert!(!sleepers.is_empty());
    let deadline = Instant::now() + Duration::from_secs(2);
    for pid in sleepers {
        while Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                Instant::now() < deadline,
                "hung fake herdr process {pid} survived the timeout"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
    fake.set_hang(false);
    fake.clear_sleepers();
    fake.clear_calls();
    assert_eq!(ok(&socket_path, "siguiente pestaña"), "tab: ok");
    assert!(!fake.calls().is_empty());

    // Super+Space cancellation while herdr hangs settles the waiting client at once.
    // First press starts Listening from Idle; the second press cancels that session.
    press_hotkey(&conn, root);
    thread::sleep(Duration::from_millis(120));
    fake.set_hang(true);
    fake.clear_sleepers();
    fake.clear_calls();
    let hung_cancel = request_in_thread(&socket_path, "cierra pestaña");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !fake.calls().iter().any(|call| call == "tab list") {
        assert!(
            Instant::now() < deadline,
            "hung herdr list was not started for the hotkey cancel test"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let cancel_at = Instant::now();
    press_hotkey(&conn, root);
    let cancelled = hung_cancel
        .recv_timeout(Duration::from_secs(2))
        .expect("hotkey-cancelled herdr client must be answered promptly");
    let cancel_delay = cancel_at.elapsed();
    assert!(
        matches!(&cancelled, Ok(Reply::Error { message }) if message == "rejected: stale"),
        "unexpected hotkey-cancel reply: {cancelled:?}"
    );
    assert!(
        cancel_delay < Duration::from_secs(1),
        "hotkey cancellation took {cancel_delay:?}"
    );
    assert_eq!(
        fake.state(),
        state_before,
        "cancelled herdr must close nothing"
    );
    for pid in fake.sleeper_pids() {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                Instant::now() < deadline,
                "hotkey-cancelled herdr process {pid} survived"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
    fake.set_hang(false);
    fake.clear_sleepers();
    fake.clear_calls();
    println!(
        "herdr cancel: Super+Space settled a hung herdr action without waiting for the timeout"
    );

    let tui_pid: u32 = lines(&fake.dir.join("tui"))
        .first()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|pid| pid.parse().ok())
        .expect("fake herdr TUI pid");
    herdr_term.stop();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Path::new(&format!("/proc/{tui_pid}")).exists() {
        assert!(
            Instant::now() < deadline,
            "fake herdr TUI process {tui_pid} survived its xterm"
        );
        thread::sleep(Duration::from_millis(20));
    }
    println!("herdr errors: failure and hung timeout showed notices and closed nothing");

    // --- 6. Uncertain terminal: no _NET_WM_PID, class Ptyxis ---------------
    let screen = &conn.setup().roots[0];
    let white = screen.white_pixel;
    let (root_depth, root_visual) = (screen.root_depth, screen.root_visual);
    let uncertain = conn.generate_id().unwrap();
    conn.create_window(
        root_depth,
        uncertain,
        root,
        50,
        50,
        300,
        200,
        0,
        WindowClass::INPUT_OUTPUT,
        root_visual,
        &CreateWindowAux::new()
            .background_pixel(white)
            .event_mask(EventMask::KEY_PRESS | EventMask::EXPOSURE),
    )
    .unwrap()
    .check()
    .unwrap();
    let wm_class = conn
        .intern_atom(false, b"WM_CLASS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property8(
        PropMode::REPLACE,
        uncertain,
        wm_class,
        AtomEnum::STRING,
        b"ptyxis\0Ptyxis\0",
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(uncertain).unwrap().check().unwrap();
    conn.flush().unwrap();
    wait_window_active(&conn, root, uncertain);
    drain_events(&conn);
    fake.clear_calls();
    assert_eq!(
        ok(&socket_path, "siguiente pestaña"),
        "notice: herdr uncertain"
    );
    assert_eq!(ok(&socket_path, "close tab"), "notice: herdr uncertain");
    assert!(
        fake.calls().is_empty(),
        "uncertain window must not reach herdr: {:?}",
        fake.calls()
    );
    thread::sleep(Duration::from_millis(150));
    drain_events(&conn);
    while let Ok(Some(event)) = conn.poll_for_event() {
        assert!(
            !matches!(event, Event::KeyPress(_)),
            "uncertain window received a key press: {event:?}"
        );
    }
    let _ = conn.destroy_window(uncertain);
    conn.flush().unwrap();
    println!("uncertain terminal: no herdr calls, no keys, notice shown");

    // --- Cleanup and keyboard map restoration ------------------------------
    assert_eq!(ok(&socket_path, "para"), "stopped");
    dilo.signal("-TERM");
    let exit = dilo
        .wait_timeout(Duration::from_secs(8))
        .expect("dilo did not exit on SIGTERM");
    assert!(exit.success(), "dilo should exit cleanly, got {exit:?}");
    assert_eq!(
        snapshot_keymap(&conn),
        keymap_before,
        "temporary keyboard map was not restored"
    );
    let dilo_log = fs::read_to_string(&dilo_stderr).unwrap_or_default();
    assert!(
        !dilo_log.contains("input failed"),
        "dilo reported an input failure: {dilo_log}"
    );
    println!("keys_tabs_end_to_end finished");
}

fn drain_events(conn: &RustConnection) {
    while let Ok(Some(_)) = conn.poll_for_event() {}
}
