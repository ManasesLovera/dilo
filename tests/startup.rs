//! Startup test: Dilo waits for audio capture and for the Xfce status area.
//!
//! On a private Xvfb display and private D-Bus session, the fake microphone source
//! reports no device for 1.5 s and a fake StatusNotifierWatcher starts after Dilo.
//! Skips cleanly when Xvfb, dbus-run-session, espeak/ffmpeg, python3-gi or the Vosk
//! models are missing.

use std::{
    fs,
    io::{self, BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use dilo::{command::Lang, ipc};

const PRIVATE_ENV: &str = "DILO_STARTUP_PRIVATE";
const TEST_NAME: &str = "startup_waits_for_audio_and_status_area";
const FPS: usize = 16_000;

#[test]
fn startup_waits_for_audio_and_status_area() {
    for tool in ["Xvfb", "dbus-run-session"] {
        if !available(tool) {
            eprintln!("SKIP {TEST_NAME}: {tool} is not available");
            return;
        }
    }
    if !python_gi_available() {
        eprintln!("SKIP {TEST_NAME}: python3 with gi is not available");
        return;
    }
    for lang in [Lang::Es, Lang::En] {
        if dilo::stt::vosk::model_dir(lang).is_none_or(|dir| !dir.is_dir()) {
            eprintln!("SKIP {TEST_NAME}: Vosk models are not installed");
            return;
        }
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
        assert!(status.success(), "private startup test failed");
        return;
    }
    run_private();
}

fn available(tool: &str) -> bool {
    Command::new("sh")
        .args(["-c", "command -v \"$1\" >/dev/null 2>&1", "sh", tool])
        .status()
        .is_ok_and(|status| status.success())
}

fn python_gi_available() -> bool {
    Command::new("python3")
        .args(["-c", "import gi; gi.require_version('Gio', '2.0')"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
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

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let base = if Path::new("/var/tmp").is_dir() {
            PathBuf::from("/var/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!("dilo-startup-e2e-{}", std::process::id()));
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

fn room(millis: u32) -> Vec<i16> {
    let count = FPS * millis as usize / 1000;
    let mut seed = 1u32;
    (0..count)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as i16 % 18
        })
        .collect()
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

const WATCHER: &str = r#"
import sys, time
import gi
gi.require_version('Gio', '2.0')
from gi.repository import Gio, GLib

log_path, delay_ms = sys.argv[1], int(sys.argv[2])
XML = """
<node>
  <interface name="org.kde.StatusNotifierWatcher">
    <method name="RegisterStatusNotifierItem">
      <arg type="s" direction="in"/>
    </method>
    <method name="RegisterStatusNotifierHost">
      <arg type="s" direction="in"/>
    </method>
    <property name="RegisteredStatusNotifierItems" type="as" access="read"/>
    <property name="IsStatusNotifierHostRegistered" type="b" access="read"/>
    <property name="ProtocolVersion" type="i" access="read"/>
    <signal name="StatusNotifierItemRegistered"><arg type="s"/></signal>
    <signal name="StatusNotifierItemUnregistered"><arg type="s"/></signal>
    <signal name="StatusNotifierHostRegistered"/>
  </interface>
</node>
"""
items = []

def log(text):
    with open(log_path, "a") as file:
        file.write(text + "\n")
        file.flush()

def on_call(conn, sender, path, iface, method, params, invocation):
    if method == "RegisterStatusNotifierItem":
        item = params.unpack()[0]
        items.append(item)
        log("registered " + item)
    invocation.return_value(None)

def on_get(conn, sender, path, iface, prop):
    if prop == "RegisteredStatusNotifierItems":
        return GLib.Variant('as', items)
    if prop == "IsStatusNotifierHostRegistered":
        return GLib.Variant('b', True)
    if prop == "ProtocolVersion":
        return GLib.Variant('i', 0)
    return None

node = Gio.DBusNodeInfo.new_for_xml(XML)
conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
Gio.DBusConnection.register_object(conn, "/StatusNotifierWatcher", node.interfaces[0], on_call, on_get, None)
loop = GLib.MainLoop()

def acquire():
    Gio.bus_own_name_on_connection(
        conn, "org.kde.StatusNotifierWatcher", Gio.BusNameOwnerFlags.NONE,
        lambda c, n: log("ready"), lambda c, n: log("lost"))
    return False

if delay_ms > 0:
    GLib.timeout_add(delay_ms, acquire)
else:
    acquire()
loop.run()
"#;

fn run_private() {
    let temp_guard = TempRoot::new();
    let temp = temp_guard.0.clone();
    let runtime = temp.join("run");
    let config = temp.join("config");
    let state = temp.join("state");
    for dir in [&runtime, &config, &state] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();

    // Start a private Xvfb display with a free number.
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
    let display = format!(":{number}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while x11rb::rust_connection::RustConnection::connect(Some(&display)).is_err() {
        assert!(Instant::now() < deadline, "Xvfb display not ready");
        thread::sleep(Duration::from_millis(20));
    }

    let wav = temp.join("silence.wav");
    write_wav(&wav, &room(8_000)).unwrap();
    let watcher_script = temp.join("watcher.py");
    fs::write(&watcher_script, WATCHER).unwrap();
    let watcher_log = temp.join("watcher.log");
    let stderr_log = temp.join("dilo.stderr");
    let socket_path = ipc::command_socket_path(&runtime);

    let stderr = fs::File::create(&stderr_log).unwrap();
    let mut dilo_cmd = Command::new(env!("CARGO_BIN_EXE_dilo"));
    dilo_cmd
        .arg("run")
        .env("XDG_SESSION_TYPE", "x11")
        .env("DISPLAY", &display)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_STATE_HOME", &state)
        .env("PULSE_SERVER", "unix:/nonexistent-dilo-startup-e2e")
        .env("DILO_FAKE_WAV", &wav)
        .env("DILO_FAKE_WAV_WAIT_MS", "1500")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NO_AT_BRIDGE")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
    let mut dilo = Proc::spawn(&mut dilo_cmd, "dilo run");

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(ipc::Reply::Ok { result }) = ipc::request_command(&socket_path, "para")
            && result == "stopped"
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dilo did not answer on its command socket"
        );
        thread::sleep(Duration::from_millis(30));
    }
    // The audio source and the status area are both missing at this point.
    thread::sleep(Duration::from_millis(200));
    assert!(
        dilo.wait_timeout(Duration::from_millis(1)).is_none(),
        "dilo exited while waiting for audio and the status area"
    );
    assert!(
        rss_kb(dilo.pid()) < 120_000,
        "speech models loaded before audio capture was ready"
    );

    // Start the status area late; Dilo should register its tray when it appears.
    let mut watcher_cmd = Command::new("python3");
    watcher_cmd
        .arg(&watcher_script)
        .arg(&watcher_log)
        .arg("800")
        .env("DISPLAY", &display) // unused by the watcher
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default(),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut watcher = Proc::spawn(&mut watcher_cmd, "fake StatusNotifierWatcher");

    // Audio becomes ready after 1.5 s; models then load and the listener starts.
    let models_deadline = Instant::now() + Duration::from_secs(30);
    while rss_kb(dilo.pid()) < 150_000 {
        assert!(
            dilo.wait_timeout(Duration::from_millis(1)).is_none(),
            "dilo exited while waiting for audio"
        );
        assert!(
            Instant::now() < models_deadline,
            "speech models did not load after audio became ready"
        );
        thread::sleep(Duration::from_millis(100));
    }

    let watcher_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let log = fs::read_to_string(&watcher_log).unwrap_or_default();
        if log.lines().any(|line| line.starts_with("registered ")) {
            break;
        }
        assert!(
            Instant::now() < watcher_deadline,
            "tray did not register once the status area appeared: {log:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    // A state change after the watcher appeared updates the tray through the
    // dedicated tray thread without panicking the IO thread.
    ipc::request_box(&socket_path).expect("open typed box");
    thread::sleep(Duration::from_millis(250));
    assert!(
        dilo.wait_timeout(Duration::from_millis(1)).is_none(),
        "dilo exited after a tray state update"
    );
    watcher.stop();

    dilo.signal("-TERM");
    let exit = dilo
        .wait_timeout(Duration::from_secs(8))
        .expect("dilo did not exit on SIGTERM");
    assert!(exit.success(), "dilo should exit cleanly, got {exit:?}");
    let stderr = fs::read_to_string(&stderr_log).unwrap_or_default();
    assert!(
        !stderr.contains("status icon unavailable") && !stderr.contains("no microphone input"),
        "dilo reported a startup failure: {stderr}"
    );
    let _ = xvfb.kill();
    let _ = xvfb.wait();
    println!(
        "startup: waited for audio and the status area, then loaded models and registered the tray"
    );
}

const NO_MIC_ENV: &str = "DILO_STARTUP_NO_MIC_PRIVATE";
const NO_MIC_TEST: &str = "dictation_without_microphone_fails_instead_of_sticking";

#[test]
fn dictation_without_microphone_fails_instead_of_sticking() {
    for tool in ["Xvfb", "dbus-run-session"] {
        if !available(tool) {
            eprintln!("SKIP {NO_MIC_TEST}: {tool} is not available");
            return;
        }
    }
    if std::env::var_os(NO_MIC_ENV).is_none() {
        let status = Command::new("dbus-run-session")
            .arg("--")
            .arg(std::env::current_exe().expect("integration test executable"))
            .args(["--exact", NO_MIC_TEST, "--nocapture", "--test-threads=1"])
            .env(NO_MIC_ENV, "1")
            .env_remove("NO_AT_BRIDGE")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .status()
            .expect("start private D-Bus session");
        assert!(status.success(), "private no-microphone test failed");
        return;
    }
    run_no_microphone();
}

fn run_no_microphone() {
    let temp_guard = TempRoot::new();
    let temp = temp_guard.0.clone();
    let runtime = temp.join("run");
    let config = temp.join("config");
    let state = temp.join("state");
    for dir in [&runtime, &config, &state] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();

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
    let display = format!(":{number}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while x11rb::rust_connection::RustConnection::connect(Some(&display)).is_err() {
        assert!(Instant::now() < deadline, "Xvfb display not ready");
        thread::sleep(Duration::from_millis(20));
    }

    let stderr_log = temp.join("dilo.stderr");
    let socket_path = ipc::command_socket_path(&runtime);
    let stderr = fs::File::create(&stderr_log).unwrap();
    let mut dilo_cmd = Command::new(env!("CARGO_BIN_EXE_dilo"));
    dilo_cmd
        .arg("run")
        .env("XDG_SESSION_TYPE", "x11")
        .env("DISPLAY", &display)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_STATE_HOME", &state)
        .env("PULSE_SERVER", "unix:/nonexistent-dilo-startup-e2e")
        .env_remove("DILO_FAKE_WAV")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NO_AT_BRIDGE")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
    let mut dilo = Proc::spawn(&mut dilo_cmd, "dilo run without microphone");

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(ipc::Reply::Ok { result }) = ipc::request_command(&socket_path, "para")
            && result == "stopped"
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dilo did not answer on its command socket"
        );
        thread::sleep(Duration::from_millis(30));
    }

    let wait_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = fs::read_to_string(&stderr_log).unwrap_or_default();
        if log.contains("waiting for microphone") {
            break;
        }
        assert!(
            Instant::now() < wait_deadline,
            "dilo did not report waiting for a microphone: {log:?}"
        );
        thread::sleep(Duration::from_millis(30));
    }

    match ipc::request_command(&socket_path, "dictado") {
        Ok(ipc::Reply::Ok { result }) => assert_eq!(result, "dictation: ok"),
        other => panic!("dictado without a microphone failed: {other:?}"),
    }
    // Dictation must fail back to Idle, not stay in Dictating: a typed key
    // command is rejected while Dictating and works again once Idle.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match ipc::request_command(&socket_path, "enter") {
            Ok(ipc::Reply::Ok { result }) if result == "key: ok" => break,
            other => assert!(
                Instant::now() < deadline,
                "dilo stayed in Dictating without a microphone: {other:?}"
            ),
        }
        thread::sleep(Duration::from_millis(50));
    }
    thread::sleep(Duration::from_millis(200));
    let log = fs::read_to_string(&stderr_log).unwrap_or_default();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("waiting for microphone"))
            .count(),
        1,
        "expected one waiting message: {log:?}"
    );
    assert!(
        !log.contains("no microphone input"),
        "old give-up message still printed: {log:?}"
    );

    dilo.signal("-TERM");
    let exit = dilo
        .wait_timeout(Duration::from_secs(8))
        .expect("dilo did not exit on SIGTERM");
    assert!(exit.success(), "dilo should exit cleanly, got {exit:?}");
    let _ = xvfb.kill();
    let _ = xvfb.wait();
    println!("startup: dictation without a microphone failed back to Idle");
}
