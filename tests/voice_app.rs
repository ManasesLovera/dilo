//! End-to-end M2 acceptance test on a private Xvfb + xfwm4 + D-Bus session.
//!
//! Synthetic WAV audio goes through the fake microphone source (`DILO_FAKE_WAV`);
//! no real microphone is opened. Skips cleanly when Xvfb, xfwm4, dbus-run-session,
//! GTK 3 development files, espeak-ng, ffmpeg or the Vosk models are unavailable.

use std::{
    fs,
    io::{self, BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use dilo::{
    command::Lang,
    ipc::{self, Reply},
    labels::{Rect, grid},
};
use x11rb::{
    connection::Connection as _,
    protocol::{xproto::*, xtest::ConnectionExt as _},
    rust_connection::RustConnection,
};

#[path = "common/mod.rs"]
mod common;

const PRIVATE_ENV: &str = "DILO_VOICE_APP_PRIVATE";
const TEST_NAME: &str = "voice_app_end_to_end";
const FPS: usize = 16_000;

#[test]
fn voice_app_end_to_end() {
    let prerequisites = [
        "Xvfb",
        "xfwm4",
        "dbus-run-session",
        "cc",
        "pkg-config",
        "espeak-ng",
        "ffmpeg",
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
    if let Some(problem) = common::missing() {
        eprintln!("SKIP {TEST_NAME}: {problem}");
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
        if self.wait_timeout(Duration::from_secs(5)).is_none() {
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
    fn start() -> Self {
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
        display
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

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        // Short path and on disk: /tmp is a small shared tmpfs and AT-SPI needs
        // short Unix socket paths.
        let base = Path::new("/var/tmp");
        let base = if base.is_dir() {
            base.to_path_buf()
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!("dilo-voice-e2e-{}", std::process::id()));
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

fn compile_fixture(temp: &Path) -> PathBuf {
    let dir = temp.join("fixture-build");
    fs::create_dir_all(&dir).expect("create fixture directory");
    // Keep the C compiler's temporary files off the small shared /tmp tmpfs.
    let compiler_tmp = temp.join("cc-tmp");
    fs::create_dir_all(&compiler_tmp).expect("create compiler temp dir");
    let binary = dir.join("voice-app");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/voice_app.c");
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
        .env("TMPDIR", &compiler_tmp)
        .status()
        .expect("compile voice-app fixture");
    assert!(status.success(), "compile voice-app fixture");
    binary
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

/// A 16 kHz mono 16-bit PCM WAV file.
fn write_wav(path: &Path, samples: &[i16]) -> io::Result<()> {
    let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend(b"RIFF");
    out.extend((36 + data.len() as u32).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(16_000u32.to_le_bytes());
    out.extend(32_000u32.to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    fs::write(path, out)
}

struct Timeline {
    samples: Vec<i16>,
}

impl Timeline {
    fn new() -> Self {
        Self {
            samples: Vec::new(),
        }
    }

    fn room(&mut self, millis: u32) {
        self.samples
            .extend(common::room(FPS * millis as usize / 1000));
    }

    fn clip(&mut self, samples: &[i16]) {
        self.samples.extend_from_slice(samples);
    }

    fn say(&mut self, text: &str, lang: Lang, speed: u32) {
        let clip = common::synth(text, lang, speed).expect("synthesize speech");
        self.clip(&clip);
    }

    fn say_trimmed(&mut self, text: &str, lang: Lang, speed: u32) {
        let mut clip = common::synth(text, lang, speed).expect("synthesize speech");
        let len = common::voiced_len(&clip);
        clip.truncate(len);
        self.clip(&clip);
    }

    fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.samples.len() as f64 / FPS as f64)
    }

    fn write(&self, path: &Path) {
        write_wav(path, &self.samples).expect("write synthetic WAV");
    }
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

fn move_pointer(conn: &RustConnection, root: Window, x: i16, y: i16) {
    conn.xtest_fake_input(6, 0, 0, root, x, y, 0)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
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
            "fixture process {pid} did not become the active window"
        );
        thread::sleep(Duration::from_millis(30));
    }
}

fn socket_ready(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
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

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn count_line(path: &Path, expected: &str) -> usize {
    lines(path).iter().filter(|line| *line == expected).count()
}

fn wait_count(path: &Path, expected: &str, count: usize, timeout: Duration) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let all = lines(path);
        if all.iter().filter(|line| *line == expected).count() >= count {
            return all;
        }
        assert!(
            Instant::now() < deadline,
            "expected {count} log lines {expected:?}, saw {all:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_prefix_count(path: &Path, prefix: &str, count: usize, timeout: Duration) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let all = lines(path);
        if all.iter().filter(|line| line.starts_with(prefix)).count() >= count {
            return all;
        }
        assert!(
            Instant::now() < deadline,
            "expected {count} log lines starting {prefix:?}, saw {all:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_button_count(path: &Path, count: usize, timeout: Duration) -> Vec<String> {
    wait_prefix_count(path, "button ", count, timeout)
}

fn click_center(line: &str) -> (i32, i32) {
    let parts: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(parts.len(), 6, "click line: {line}");
    assert_eq!(parts[0], "click");
    (
        parts[1].parse().expect("click local x"),
        parts[2].parse().expect("click local y"),
    )
}

fn grid_center(width: u32, height: u32, path: [u32; 3]) -> (i32, i32) {
    let mut area = Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    for (level, number) in path[..2].iter().enumerate() {
        let cell = grid::cells(area, level as u8)
            .into_iter()
            .find(|cell| cell.number == *number)
            .expect("grid cell");
        area = cell.rect;
    }
    grid::cells(area, 2)
        .into_iter()
        .find(|cell| cell.number == path[2])
        .expect("point cell")
        .rect
        .center()
}

fn warm_labels(path: &Path, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match ipc::request_command(path, "etiquetas") {
            Ok(Reply::Ok { result }) if result == expected => {
                let _ = ipc::request_command(path, "para");
                return;
            }
            _ => {}
        }
        let _ = ipc::request_command(path, "para");
        assert!(
            Instant::now() < deadline,
            "labels never became {expected:?} while warming the cache"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn scroll_in_range(path: &Path, direction: &str) -> usize {
    let count = count_line(path, &format!("scroll {direction}"));
    assert!(
        (1..=3).contains(&count),
        "unexpected scroll {direction} count: {count}"
    );
    count
}

fn rss_kb(pid: u32) -> u64 {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    status
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            (parts.next() == Some("VmRSS:")).then(|| parts.next()?.parse().ok())?
        })
        .unwrap_or(0)
}

fn wait_models_loaded(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while rss_kb(pid) < 150_000 {
        assert!(
            Instant::now() < deadline,
            "speech models did not load into process {pid}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn task_ticks(task: &Path) -> u64 {
    let stat = fs::read_to_string(task.join("stat")).unwrap_or_default();
    let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
        return 0;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.len() <= 12 {
        return 0;
    }
    let utime: u64 = fields[11].parse().unwrap_or(0);
    let stime: u64 = fields[12].parse().unwrap_or(0);
    utime + stime
}

fn cpu_ticks(pid: u32) -> u64 {
    let mut total = 0;
    if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
        for task in tasks.flatten() {
            total += task_ticks(&task.path());
        }
    }
    total
}

/// Thread count and CPU ticks of the Vosk decoder threads.
fn vosk_threads(pid: u32) -> (usize, u64) {
    let mut count = 0;
    let mut ticks = 0;
    if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
        for task in tasks.flatten() {
            let comm = fs::read_to_string(task.path().join("comm")).unwrap_or_default();
            if comm.trim().starts_with("vosk") {
                count += 1;
                ticks += task_ticks(&task.path());
            }
        }
    }
    (count, ticks)
}

fn clk_tck() -> u64 {
    Command::new("getconf")
        .arg("CLK_TCK")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(100)
}

fn toml_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn spawn_fixture(
    binary: &Path,
    display: &str,
    runtime: &Path,
    log: &Path,
    mode: Option<&str>,
) -> Proc {
    let mut command = Command::new(binary);
    if let Some(mode) = mode {
        command.arg(mode);
    }
    command
        .env("DISPLAY", display)
        .env("TMPDIR", runtime)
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
    Proc::spawn(&mut command, "voice-app fixture")
}

fn run_private() {
    let temp_guard = TempRoot::new();
    let temp = temp_guard.0.clone();
    let runtime_dir = temp.join("run");
    let config_dir = temp.join("config");
    let bin_dir = temp.join("bin");
    let log_path = temp.join("fixture.log");
    let open_log = temp.join("open.log");
    let stderr_log = temp.join("dilo.stderr");
    let wav_path = temp.join("scenario.wav");
    let pwned = temp.join("pwned");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    let fake_open = bin_dir.join("fake-open");
    fs::write(
        &fake_open,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$DILO_OPEN_LOG\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_open, fs::Permissions::from_mode(0o755)).unwrap();
    let open_args = [
        "one;two".to_owned(),
        format!("$(touch {})", pwned.display()),
    ];
    let config_text = |wake: bool| {
        format!(
            "wake_word = {wake}\n\n[apps]\nterminal = [{}, {}, {}]\n",
            toml_string(&fake_open.display().to_string()),
            toml_string(&open_args[0]),
            toml_string(&open_args[1]),
        )
    };
    let write_config = |wake: bool| {
        let dir = config_dir.join("dilo");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), config_text(wake)).unwrap();
    };

    let display = Display::start();
    let _ = Command::new("setxkbmap")
        .args(["-layout", "us"])
        .env("DISPLAY", &display.name)
        .env_remove("WAYLAND_DISPLAY")
        .status();
    let fixture_bin = compile_fixture(&temp);
    let (conn, root) = display.connect();
    let keymap_before = snapshot_keymap(&conn);
    let exe = env!("CARGO_BIN_EXE_dilo");
    let socket_path = ipc::command_socket_path(&runtime_dir);

    // One fixture app with two accessible buttons Alpha and Beta.
    let _ = fs::write(&log_path, "");
    let mut fixture = spawn_fixture(&fixture_bin, &display.name, &runtime_dir, &log_path, None);
    let fixture_window = wait_active(&conn, root, fixture.pid());
    let geometry = conn.get_geometry(fixture_window).unwrap().reply().unwrap();
    let translated = conn
        .translate_coordinates(fixture_window, root, 0, 0)
        .unwrap()
        .reply()
        .unwrap();
    let pointer = (
        (translated.dst_x + i16::try_from(geometry.width / 2).unwrap_or(0)).clamp(10, 1200) as i16,
        (translated.dst_y + i16::try_from(geometry.height / 2).unwrap_or(0)).clamp(10, 700) as i16,
    );
    move_pointer(&conn, root, pointer.0, pointer.1);
    wait_active(&conn, root, fixture.pid());

    let spawn_dilo = |wav: &Path| -> Proc {
        let _ = fs::write(&stderr_log, "");
        let stderr = fs::File::create(&stderr_log).expect("create stderr log");
        let mut command = Command::new(exe);
        command
            .arg("run")
            .env("DISPLAY", &display.name)
            .env("TMPDIR", &runtime_dir)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("PULSE_SERVER", "unix:/nonexistent-dilo-voice-e2e")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin_dir.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("DILO_OPEN_LOG", &open_log)
            .env("DILO_FAKE_WAV", wav)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("NO_AT_BRIDGE")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE")
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr));
        Proc::spawn(&mut command, "dilo run")
    };
    let reset_logs = || {
        let _ = fs::write(&log_path, "");
        let _ = fs::write(&open_log, "");
    };
    let open_calls = |log: &Path| {
        lines(log)
            .iter()
            .filter(|line| line.as_str() == open_args[0])
            .count()
    };
    let stop_clean = |dilo: &mut Proc| {
        dilo.signal("-TERM");
        let exit = dilo
            .wait_timeout(Duration::from_secs(8))
            .expect("dilo did not exit on SIGTERM");
        assert!(exit.success(), "dilo should exit cleanly, got {exit:?}");
    };

    // --- Scenario 1: Spanish wake, ambiguous number, scroll, open, cancel ---
    write_config(true);
    reset_logs();
    let mut timeline = Timeline::new();
    timeline.room(1000);
    timeline.say("hey dilo etiquetas", Lang::Es, 130);
    timeline.room(700);
    timeline.say("clic uno", Lang::Es, 130);
    timeline.room(900);
    timeline.say("sube", Lang::Es, 130);
    timeline.room(600);
    timeline.say("baja", Lang::Es, 130);
    timeline.room(600);
    timeline.say("abre terminal", Lang::Es, 130);
    timeline.room(800);
    timeline.say("para", Lang::Es, 175);
    timeline.room(800);
    // No wake word after "para": this must not open a second time.
    timeline.say("abre terminal", Lang::Es, 130);
    timeline.room(1200);
    timeline.write(&wav_path);
    let mut dilo = spawn_dilo(&wav_path);
    socket_ready(&socket_path);
    warm_labels(&socket_path, "labels: 2");
    let buttons = wait_button_count(&log_path, 1, Duration::from_secs(35));
    assert_eq!(
        buttons.iter().filter(|l| l.starts_with("button ")).count(),
        1,
        "a wrong button was clicked: {buttons:?}"
    );
    wait_count(&open_log, open_args[0].as_str(), 1, Duration::from_secs(25));
    wait_count(&log_path, "scroll down", 1, Duration::from_secs(10));
    thread::sleep(Duration::from_secs(6));
    assert_eq!(
        open_calls(&open_log),
        1,
        "open ran after para: {:?}",
        lines(&open_log)
    );
    assert_eq!(
        lines(&log_path)
            .iter()
            .filter(|l| l.starts_with("button "))
            .count(),
        1
    );
    let up = scroll_in_range(&log_path, "up");
    let down = scroll_in_range(&log_path, "down");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(count_line(&log_path, "scroll up"), up);
    assert_eq!(count_line(&log_path, "scroll down"), down);
    assert!(!pwned.exists(), "an argument was interpreted by a shell");
    let opened = lines(&open_log);
    assert!(
        opened.contains(&"one;two".to_owned())
            && opened.contains(&format!("$(touch {})", pwned.display())),
        "unexpected launcher arguments: {opened:?}"
    );
    println!(
        "scenario 1: Spanish hey dilo wake, click, scroll up/down, open without shell, para cancelled"
    );
    stop_clean(&mut dilo);

    // --- Scenario 2: "hey dilo", pause, English commands, stop cancels ---
    reset_logs();
    let mut timeline = Timeline::new();
    timeline.room(1000);
    timeline.say("hey dilo", Lang::Es, 175);
    timeline.room(350);
    timeline.say("labels", Lang::En, 130);
    timeline.room(900);
    timeline.say("click one", Lang::En, 130);
    timeline.room(900);
    timeline.say("scroll up", Lang::En, 130);
    timeline.room(700);
    timeline.say("scroll down", Lang::En, 130);
    timeline.room(700);
    timeline.say("stop", Lang::En, 175);
    timeline.room(900);
    // Ignored after stop: must not show labels or click again.
    timeline.say("labels", Lang::En, 130);
    timeline.room(800);
    timeline.say("click one", Lang::En, 130);
    timeline.room(1200);
    timeline.write(&wav_path);
    let mut dilo = spawn_dilo(&wav_path);
    socket_ready(&socket_path);
    warm_labels(&socket_path, "labels: 2");
    wait_button_count(&log_path, 1, Duration::from_secs(35));
    wait_count(&log_path, "scroll down", 1, Duration::from_secs(15));
    thread::sleep(Duration::from_secs(6));
    assert_eq!(
        lines(&log_path)
            .iter()
            .filter(|l| l.starts_with("button "))
            .count(),
        1,
        "{:?}",
        lines(&log_path)
    );
    let up = scroll_in_range(&log_path, "up");
    let down = scroll_in_range(&log_path, "down");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(count_line(&log_path, "scroll up"), up);
    assert_eq!(count_line(&log_path, "scroll down"), down);
    assert_eq!(open_calls(&open_log), 0);
    println!("scenario 2: hey dilo pause, English labels/click/scroll, stop cancelled");
    stop_clean(&mut dilo);

    // --- Scenario 3: wake word must be first after silence; no wrong command ---
    reset_logs();
    let mut timeline = Timeline::new();
    timeline.room(1000);
    timeline.say("etiquetas", Lang::Es, 130);
    timeline.room(500);
    // Bare "dilo" and near-homophones must not wake or run a command.
    timeline.say("dilo etiquetas", Lang::Es, 130);
    timeline.room(500);
    timeline.say("digo", Lang::Es, 130);
    timeline.room(500);
    timeline.say("digo etiquetas", Lang::Es, 130);
    timeline.room(500);
    timeline.say("hola hey dilo etiquetas", Lang::Es, 130);
    timeline.room(500);
    timeline.say("etiquetas hey dilo", Lang::Es, 130);
    timeline.room(500);
    timeline.say("digo que sí", Lang::Es, 130);
    timeline.room(500);
    timeline.say("el hilo", Lang::Es, 130);
    timeline.room(500);
    timeline.say("hola mundo", Lang::Es, 130);
    timeline.room(600);
    timeline.say("abre terminal", Lang::Es, 130);
    timeline.room(900);
    timeline.say("hey dilo etiquetas", Lang::Es, 130);
    timeline.room(800);
    timeline.say("clic uno", Lang::Es, 130);
    timeline.room(1200);
    timeline.write(&wav_path);
    let mut dilo = spawn_dilo(&wav_path);
    socket_ready(&socket_path);
    warm_labels(&socket_path, "labels: 2");
    wait_button_count(&log_path, 1, Duration::from_secs(40));
    thread::sleep(Duration::from_secs(3));
    assert_eq!(open_calls(&open_log), 0, "a non-wake phrase ran a command");
    assert_eq!(
        lines(&log_path)
            .iter()
            .filter(|l| l.starts_with("button "))
            .count(),
        1,
        "a non-wake phrase ran a command: {:?}",
        lines(&log_path)
    );
    assert_eq!(count_line(&log_path, "button 1"), 0);
    println!("scenario 3: wake position rejected bare dilo, digo and non-wake phrases");
    stop_clean(&mut dilo);

    // --- Scenario 4a: Super+Space starts listening; pressed again cancels ---
    reset_logs();
    let mut timeline = Timeline::new();
    timeline.room(1000);
    timeline.say("sube", Lang::Es, 130);
    timeline.room(2200);
    timeline.say("etiquetas", Lang::Es, 130);
    timeline.room(800);
    timeline.say("clic uno", Lang::Es, 130);
    timeline.room(1800);
    timeline.say("hey dilo etiquetas", Lang::Es, 130);
    timeline.room(800);
    timeline.say("clic uno", Lang::Es, 130);
    timeline.room(1200);
    timeline.write(&wav_path);
    let mut dilo = spawn_dilo(&wav_path);
    socket_ready(&socket_path);
    warm_labels(&socket_path, "labels: 2");
    press_hotkey(&conn, root);
    wait_count(&log_path, "scroll up", 1, Duration::from_secs(30));
    press_hotkey(&conn, root);
    wait_button_count(&log_path, 1, Duration::from_secs(30));
    thread::sleep(Duration::from_secs(3));
    let up = scroll_in_range(&log_path, "up");
    assert_eq!(count_line(&log_path, "scroll up"), up);
    assert_eq!(
        lines(&log_path)
            .iter()
            .filter(|l| l.starts_with("button "))
            .count(),
        1,
        "the cancelled listening session ran a command: {:?}",
        lines(&log_path)
    );
    assert_eq!(open_calls(&open_log), 0);
    println!("scenario 4a: Super+Space listened without wake, second press cancelled");
    stop_clean(&mut dilo);

    // --- Scenario 4b: wake word off leaves Super+Space only ---
    write_config(false);
    reset_logs();
    let mut timeline = Timeline::new();
    timeline.room(1000);
    timeline.say("hey dilo etiquetas", Lang::Es, 130);
    timeline.room(700);
    timeline.say("etiquetas", Lang::Es, 130);
    timeline.room(700);
    timeline.say("clic uno", Lang::Es, 130);
    timeline.room(1000);
    timeline.write(&wav_path);
    let mut dilo = spawn_dilo(&wav_path);
    socket_ready(&socket_path);
    wait_models_loaded(dilo.pid());
    thread::sleep(timeline.duration() + Duration::from_millis(1500));
    assert!(
        lines(&log_path).is_empty(),
        "wake word off still activated: {:?}",
        lines(&log_path)
    );
    assert_eq!(open_calls(&open_log), 0);
    match ipc::request_command(&socket_path, "clic 1") {
        Ok(Reply::Error { message }) => assert_eq!(message, "rejected: unknown label"),
        other => panic!("click should be rejected without labels: {other:?}"),
    }
    stop_clean(&mut dilo);

    reset_logs();
    let mut timeline = Timeline::new();
    timeline.room(800);
    timeline.say("etiquetas", Lang::Es, 130);
    timeline.room(700);
    timeline.say("clic uno", Lang::Es, 130);
    timeline.room(800);
    timeline.write(&wav_path);
    let mut dilo = spawn_dilo(&wav_path);
    socket_ready(&socket_path);
    warm_labels(&socket_path, "labels: 2");
    press_hotkey(&conn, root);
    wait_button_count(&log_path, 1, Duration::from_secs(30));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        lines(&log_path)
            .iter()
            .filter(|l| l.starts_with("button "))
            .count(),
        1
    );
    println!("scenario 4b: wake word disabled, Super+Space still listens");
    stop_clean(&mut dilo);

    // --- Scenario 5: grid fallback, ambiguous numbers, labels language ---
    fixture.stop();
    write_config(true);
    reset_logs();
    let mut grid_fixture = spawn_fixture(
        &fixture_bin,
        &display.name,
        &runtime_dir,
        &log_path,
        Some("--grid"),
    );
    let grid_window = wait_active(&conn, root, grid_fixture.pid());
    let grid_geometry = conn.get_geometry(grid_window).unwrap().reply().unwrap();
    let grid_translated = conn
        .translate_coordinates(grid_window, root, 0, 0)
        .unwrap()
        .reply()
        .unwrap();
    move_pointer(
        &conn,
        root,
        (grid_translated.dst_x + 200) as i16,
        (grid_translated.dst_y + 150) as i16,
    );
    let mut timeline = Timeline::new();
    timeline.room(1000);
    timeline.say("hey dilo etiquetas", Lang::Es, 130);
    timeline.room(700);
    // 41..48 are on the grid: "clic cuarenta" plus "y ocho" must wait and pick 48.
    timeline.say_trimmed("clic cuarenta", Lang::Es, 130);
    timeline.room(150);
    timeline.say("y ocho", Lang::Es, 130);
    timeline.room(700);
    timeline.say("clic uno", Lang::Es, 130);
    timeline.room(700);
    timeline.say("clic uno", Lang::Es, 130);
    timeline.room(1000);
    // Labels opened in English, then an ambiguous English number.
    timeline.say("labels", Lang::En, 130);
    timeline.room(700);
    timeline.say_trimmed("click thirty", Lang::En, 130);
    timeline.room(150);
    timeline.say("two", Lang::En, 130);
    timeline.room(700);
    timeline.say("click one", Lang::En, 130);
    timeline.room(700);
    timeline.say("click one", Lang::En, 130);
    timeline.room(1200);
    timeline.write(&wav_path);
    let mut dilo = spawn_dilo(&wav_path);
    socket_ready(&socket_path);
    let clicks = wait_prefix_count(&log_path, "click ", 2, Duration::from_secs(50));
    let click_lines: Vec<&String> = clicks.iter().filter(|l| l.starts_with("click ")).collect();
    assert_eq!(click_lines.len(), 2, "{clicks:?}");
    let width = u32::from(grid_geometry.width);
    let height = u32::from(grid_geometry.height);
    for (line, number) in [(click_lines[0], 48u32), (click_lines[1], 32u32)] {
        let actual = click_center(line);
        let expected = grid_center(width, height, [number, 1, 1]);
        assert!(
            (actual.0 - expected.0).abs() <= 1 && (actual.1 - expected.1).abs() <= 1,
            "grid path for {number} clicked {actual:?}, expected {expected:?} ({line})"
        );
    }
    assert_eq!(open_calls(&open_log), 0);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        lines(&log_path)
            .iter()
            .filter(|l| l.starts_with("click "))
            .count(),
        2
    );
    println!(
        "scenario 5: grid ambiguous numbers 48 (Spanish) and 32 (English) clicked their cells"
    );
    stop_clean(&mut dilo);
    grid_fixture.stop();

    // Independent keymap was not disturbed during the runs.
    assert_eq!(snapshot_keymap(&conn), keymap_before);

    // --- Idle CPU and total RSS over three minutes of silence ---
    let mut timeline = Timeline::new();
    timeline.room(200_000);
    timeline.write(&wav_path);
    write_config(true);
    reset_logs();
    let mut dilo = spawn_dilo(&wav_path);
    let pid = dilo.pid();
    socket_ready(&socket_path);
    wait_models_loaded(pid);
    thread::sleep(Duration::from_secs(2));
    let clk = clk_tck();
    let started = Instant::now();
    let start_ticks = cpu_ticks(pid);
    let (vosk_count, start_vosk) = vosk_threads(pid);
    assert_eq!(vosk_count, 2, "Vosk decoder threads are missing");
    let mut peak_rss = rss_kb(pid);
    let sample_window = Duration::from_secs(180);
    while started.elapsed() < sample_window {
        thread::sleep(Duration::from_millis(500));
        peak_rss = peak_rss.max(rss_kb(pid));
        assert!(
            dilo.wait_timeout(Duration::from_millis(1)).is_none(),
            "dilo stopped during the idle measurement"
        );
    }
    let elapsed = started.elapsed();
    let delta_ticks = cpu_ticks(pid).saturating_sub(start_ticks);
    let (vosk_after, vosk_ticks) = vosk_threads(pid);
    let cpu_percent = delta_ticks as f64 / clk as f64 / elapsed.as_secs_f64() * 100.0;
    let peak_mb = peak_rss as f64 / 1024.0;
    println!(
        "idle: {cpu_percent:.3}% of one core and peak total RSS {peak_mb:.1} MB over {:.1} s; Vosk threads: {} ticks",
        elapsed.as_secs_f64(),
        vosk_ticks.saturating_sub(start_vosk)
    );
    assert_eq!(vosk_after, vosk_count);
    assert_eq!(
        vosk_ticks,
        start_vosk,
        "Vosk ran during silence: {} ticks",
        vosk_ticks.saturating_sub(start_vosk)
    );
    assert!(
        cpu_percent < 5.0,
        "idle CPU {cpu_percent:.3}% exceeded 5% of one core"
    );
    assert!(peak_mb < 400.0, "peak RSS {peak_mb:.1} MB exceeded 400 MB");
    stop_clean(&mut dilo);
    let mut stderr = String::new();
    use std::io::Read as _;
    if let Ok(mut file) = fs::File::open(&stderr_log) {
        let _ = file.read_to_string(&mut stderr);
    }
    assert!(
        !stderr.contains("fake audio unavailable")
            && !stderr.contains("microphone unavailable")
            && !stderr.contains("speech models unavailable"),
        "dilo reported a voice error: {stderr}"
    );
}
