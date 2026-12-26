//! End-to-end M5 dictation acceptance on a private Xvfb + xfwm4 + D-Bus session.
//!
//! Synthetic speech goes through the fake microphone source (`DILO_FAKE_WAV`) and a
//! local fake OpenRouter server records every request. No real API is called.

use std::{
    collections::VecDeque,
    fs,
    io::{self, BufRead as _, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use dilo::{
    command::Lang,
    ipc::{self, Reply},
    stt::openrouter::{MODELS_PATH, TRANSCRIPTIONS_PATH},
};
use x11rb::{connection::Connection as _, protocol::xproto::*, rust_connection::RustConnection};

#[path = "common/mod.rs"]
mod common;

const PRIVATE_ENV: &str = "DILO_DICTATION_APP_PRIVATE";
const TEST_NAME: &str = "dictation_app_end_to_end";
const FPS: usize = 16_000;
const DUMMY_KEY: &str = "sk-or-v1-DUMMY_SECRET_KEY_DICTATION_E2E";

#[test]
fn dictation_app_end_to_end() {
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
        io::BufReader::new(stdout)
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
        let dir = std::env::temp_dir().join(format!("dilo-dictation-e2e-{}", std::process::id()));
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
    let dir = temp.join("fixture-build");
    fs::create_dir_all(&dir).expect("create fixture directory");
    let compiler_tmp = temp.join("cc-tmp");
    fs::create_dir_all(&compiler_tmp).expect("create compiler temp dir");
    let binary = dir.join("text-app");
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
        .env("TMPDIR", &compiler_tmp)
        .status()
        .expect("compile text-app fixture");
    assert!(status.success(), "compile text-app fixture");
    binary
}

fn start_text_app(binary: &Path, display: &str, runtime: &Path, log: &Path) -> Proc {
    let _ = fs::write(log, "");
    let mut command = Command::new(binary);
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
    Proc::spawn(&mut command, "text-app fixture")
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

fn wait_window_active(conn: &RustConnection, root: Window, window: Window) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while active_window(conn, root) != Some(window) {
        assert!(Instant::now() < deadline, "window did not become active");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(100));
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
    String::from_utf8_lossy(&bytes).into_owned()
}

fn buffer_now(log: &Path) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    text.lines()
        .rev()
        .find_map(|line| line.strip_prefix("buffer "))
        .and_then(|rest| rest.split_once(' ').map(|(_, hex)| decode_hex(hex)))
        .unwrap_or_default()
}

fn wait_buffer_at_least(log: &Path, expected: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let current = buffer_now(log);
        if current.contains(expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected buffer to contain {expected:?}, got {current:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_buffer_exact(log: &Path, expected: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let current = buffer_now(log);
        if current == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected buffer {expected:?}, got {current:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_stderr(path: &Path, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let text = fs::read_to_string(path).unwrap_or_default();
        if text.contains(needle) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "stderr did not contain {needle:?}: {text}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn count_line(path: &Path, expected: &str) -> usize {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == expected)
        .count()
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

fn command_ok(path: &Path, phrase: &str) -> String {
    match ipc::request_command(path, phrase) {
        Ok(Reply::Ok { result }) => result,
        other => panic!("command {phrase:?} failed: {other:?}"),
    }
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

    fn say(&mut self, text: &str, lang: Lang, speed: u32) {
        let clip = common::synth(text, lang, speed).expect("synthesize speech");
        self.samples.extend_from_slice(&clip);
    }

    fn write(&self, path: &Path) {
        write_wav(path, &self.samples).expect("write synthetic WAV");
    }
}

// ---------------------------------------------------------------------------
// Local fake OpenRouter server

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    auth: Option<String>,
}

#[derive(Default)]
struct Ctl {
    warm_hold: bool,
    warm_visible: usize,
    warm_done: usize,
    post_hold: bool,
    post_release: bool,
    post_visible: usize,
    post_done: usize,
    post_aborted: bool,
    texts: VecDeque<String>,
    requests: Vec<Recorded>,
}

struct Shared {
    ctl: Mutex<Ctl>,
    cv: Condvar,
}

struct FakeServer {
    base_url: String,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
}

impl FakeServer {
    fn start(warm_hold: bool, post_hold: bool, texts: &[&str]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(Shared {
            ctl: Mutex::new(Ctl {
                warm_hold,
                post_hold,
                texts: texts.iter().map(|text| (*text).to_owned()).collect(),
                ..Ctl::default()
            }),
            cv: Condvar::new(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let accept_stop = stop.clone();
        let accept_shared = shared.clone();
        let accept = thread::spawn(move || {
            while !accept_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let shared = accept_shared.clone();
                        thread::spawn(move || handle_connection(stream, shared));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            shared,
            stop,
            accept: Some(accept),
        }
    }

    fn wait<F: Fn(&Ctl) -> bool>(&self, predicate: F, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut ctl = self.shared.ctl.lock().unwrap();
        loop {
            if predicate(&ctl) {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return predicate(&ctl);
            };
            let (guard, wait) = self.shared.cv.wait_timeout(ctl, remaining).unwrap();
            ctl = guard;
            if wait.timed_out() {
                return predicate(&ctl);
            }
        }
    }

    fn requests(&self) -> Vec<Recorded> {
        self.shared.ctl.lock().unwrap().requests.clone()
    }

    fn post_count(&self) -> usize {
        self.shared.ctl.lock().unwrap().post_visible
    }

    fn post_done(&self) -> usize {
        self.shared.ctl.lock().unwrap().post_done
    }

    fn release_warm(&self) {
        let mut ctl = self.shared.ctl.lock().unwrap();
        ctl.warm_hold = false;
        self.shared.cv.notify_all();
    }

    fn release_post(&self) {
        let mut ctl = self.shared.ctl.lock().unwrap();
        ctl.post_release = true;
        self.shared.cv.notify_all();
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.release_warm();
        self.release_post();
        self.stop.store(true, Ordering::Relaxed);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

fn write_response(stream: &mut TcpStream, status: u16, reason: &str, body: &str) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())
}

fn handle_connection(mut stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::new();
    while let Some(request) = read_request(&mut stream, &mut buf) {
        let models = request.method == "GET" && request.path == MODELS_PATH;
        let transcribe = request.method == "POST" && request.path == TRANSCRIPTIONS_PATH;
        {
            let mut ctl = shared.ctl.lock().unwrap();
            ctl.requests.push(request);
            if models {
                ctl.warm_visible += 1;
            }
            if transcribe {
                ctl.post_visible += 1;
            }
            shared.cv.notify_all();
        }
        if models {
            {
                let mut ctl = shared.ctl.lock().unwrap();
                while ctl.warm_hold {
                    ctl = shared.cv.wait(ctl).unwrap();
                }
            }
            if write_response(&mut stream, 200, "OK", r#"{"data":[]}"#).is_err() {
                break;
            }
            {
                let mut ctl = shared.ctl.lock().unwrap();
                ctl.warm_done += 1;
                shared.cv.notify_all();
            }
        } else if transcribe {
            let (hold, text) = {
                let mut ctl = shared.ctl.lock().unwrap();
                let text = ctl
                    .texts
                    .pop_front()
                    .unwrap_or_else(|| "fallback".to_owned());
                (ctl.post_hold, text)
            };
            let mut aborted = false;
            if hold {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
                loop {
                    {
                        let ctl = shared.ctl.lock().unwrap();
                        if ctl.post_release {
                            break;
                        }
                    }
                    let mut probe = [0u8; 1];
                    match stream.read(&mut probe) {
                        Ok(0) => {
                            aborted = true;
                            break;
                        }
                        Ok(_) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => {
                            aborted = true;
                            break;
                        }
                    }
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            }
            if aborted {
                {
                    let mut ctl = shared.ctl.lock().unwrap();
                    ctl.post_aborted = true;
                    shared.cv.notify_all();
                }
                return;
            }
            let body = serde_json::json!({
                "text": text,
                "usage": {
                    "audio_duration_seconds": 0.5,
                    "cost": 0.000_1
                }
            })
            .to_string();
            if write_response(&mut stream, 200, "OK", &body).is_err() {
                break;
            }
            {
                let mut ctl = shared.ctl.lock().unwrap();
                ctl.post_done += 1;
                shared.cv.notify_all();
            }
        } else {
            let _ = write_response(&mut stream, 404, "Not Found", r#"{"error":"unknown"}"#);
        }
    }
}

fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<Recorded> {
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return None;
            }
            Err(_) => return None,
        }
    };
    let header = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut content_length = 0usize;
    let mut auth = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("authorization") {
                auth = Some(value.trim().to_owned());
            }
        }
    }
    while buf.len() < header_end + content_length {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return None;
            }
            Err(_) => return None,
        }
    }
    buf.drain(..header_end + content_length);
    Some(Recorded { method, path, auth })
}

// ---------------------------------------------------------------------------
// Dilo process helpers

struct DiloOptions<'a> {
    wav: &'a Path,
    base_url: &'a str,
    key: Option<&'a str>,
    cap: Option<&'a str>,
    state_home: &'a Path,
    stderr: &'a Path,
}

fn spawn_dilo(
    display: &str,
    runtime: &Path,
    config_home: &Path,
    options: &DiloOptions<'_>,
) -> Proc {
    let _ = fs::write(options.stderr, "");
    let stderr = fs::File::create(options.stderr).expect("create stderr log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_dilo"));
    command
        .arg("run")
        .env("XDG_SESSION_TYPE", "x11")
        .env("DISPLAY", display)
        .env("TMPDIR", runtime)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_STATE_HOME", options.state_home)
        .env("PULSE_SERVER", "unix:/nonexistent-dilo-dictation-e2e")
        .env("DILO_FAKE_WAV", options.wav)
        .env("DILO_OPENROUTER_BASE_URL", options.base_url)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NO_AT_BRIDGE")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
    match options.key {
        Some(key) => {
            command.env("OPENROUTER_API_KEY", key);
        }
        None => {
            command.env_remove("OPENROUTER_API_KEY");
        }
    }
    if let Some(cap) = options.cap {
        command.env("DILO_DICTATION_CAP_USD", cap);
    } else {
        command.env_remove("DILO_DICTATION_CAP_USD");
    }
    Proc::spawn(&mut command, "dilo run")
}

fn stop_clean(dilo: &mut Proc) {
    dilo.signal("-TERM");
    let exit = dilo
        .wait_timeout(Duration::from_secs(8))
        .expect("dilo did not exit on SIGTERM");
    assert!(exit.success(), "dilo should exit cleanly, got {exit:?}");
}

fn run_private() {
    let temp_guard = TempRoot::new();
    let temp = temp_guard.0.clone();
    let runtime = temp.join("run");
    let config_home = temp.join("config");
    fs::create_dir_all(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&config_home).unwrap();
    let display = Display::start();
    let _ = Command::new("setxkbmap")
        .args(["-layout", "us"])
        .env("DISPLAY", &display.name)
        .env_remove("WAYLAND_DISPLAY")
        .status();
    let (conn, root) = display.connect();
    let text_bin = compile_text_app(&temp);
    let socket_path = ipc::command_socket_path(&runtime);

    // --- Scenario A: no audio before activation, warm gate, insertion, sentence ---
    {
        let dir = temp.join("scenario-a");
        let state_home = dir.join("state");
        fs::create_dir_all(&state_home).unwrap();
        let log = dir.join("buffer.log");
        fs::create_dir_all(&dir).unwrap();
        let mut fixture = start_text_app(&text_bin, &display.name, &runtime, &log);
        wait_active(&conn, root, fixture.pid());
        let server = FakeServer::start(true, false, &["Hola mundo 123", "para la música"]);
        let wav = dir.join("scenario.wav");
        let mut timeline = Timeline::new();
        timeline.room(1500);
        timeline.say("hola mundo", Lang::Es, 150);
        timeline.room(1500);
        timeline.say("hey dilo", Lang::Es, 175);
        timeline.room(500);
        timeline.say("dictado", Lang::Es, 150);
        timeline.room(1000);
        timeline.say("hola mundo", Lang::Es, 150);
        timeline.room(3200);
        timeline.say("dictado", Lang::Es, 150);
        timeline.room(1000);
        timeline.say("para la música", Lang::Es, 150);
        timeline.room(1500);
        timeline.write(&wav);
        let stderr = dir.join("dilo.stderr");
        let mut dilo = spawn_dilo(
            &display.name,
            &runtime,
            &config_home,
            &DiloOptions {
                wav: &wav,
                base_url: &server.base_url,
                key: Some(DUMMY_KEY),
                cap: None,
                state_home: &state_home,
                stderr: &stderr,
            },
        );
        socket_ready(&socket_path);
        wait_models_loaded(dilo.pid());
        thread::sleep(Duration::from_millis(2500));
        assert!(
            server.requests().is_empty(),
            "requests were sent before dictation activation: {:?}",
            server.requests()
        );
        assert!(
            server.wait(|ctl| ctl.warm_visible >= 1, Duration::from_secs(10)),
            "warm-up request did not arrive after activation"
        );
        thread::sleep(Duration::from_millis(3500));
        assert_eq!(
            server.post_count(),
            0,
            "audio was sent while the connection was still warming"
        );
        server.release_warm();
        assert!(
            server.wait(|ctl| ctl.post_visible >= 1, Duration::from_secs(5)),
            "transcription request did not arrive after warm-up"
        );
        wait_buffer_at_least(&log, "Hola mundo 123", Duration::from_secs(8));
        wait_buffer_at_least(
            &log,
            "Hola mundo 123para la música",
            Duration::from_secs(12),
        );
        assert_eq!(
            buffer_now(&log),
            "Hola mundo 123para la música",
            "unexpected inserted text"
        );
        assert_eq!(
            count_line(&log, "key Return 0"),
            0,
            "dictation pressed Enter"
        );
        let requests = server.requests();
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, MODELS_PATH);
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, TRANSCRIPTIONS_PATH);
        assert_eq!(
            requests[1].auth.as_deref(),
            Some(format!("Bearer {DUMMY_KEY}").as_str())
        );
        assert!(
            server.wait(|ctl| ctl.post_visible >= 2, Duration::from_secs(12)),
            "sentence with stop word was not sent as dictation text"
        );
        stop_clean(&mut dilo);
        let stderr_text = fs::read_to_string(&stderr).unwrap_or_default();
        assert!(
            !stderr_text.contains(DUMMY_KEY),
            "API key leaked into stderr"
        );
        println!(
            "scenario A: no requests before activation, warm-gated audio, both dictations inserted without Enter"
        );
        fixture.stop();
    }

    // --- Scenario B: focus change before insertion ---
    {
        let dir = temp.join("scenario-b");
        let state_home = dir.join("state");
        fs::create_dir_all(&state_home).unwrap();
        let log_one = dir.join("one.log");
        let log_two = dir.join("two.log");
        let mut first = start_text_app(&text_bin, &display.name, &runtime, &log_one);
        wait_active(&conn, root, first.pid());
        let mut second = start_text_app(&text_bin, &display.name, &runtime, &log_two);
        wait_active(&conn, root, second.pid());
        wait_active(&conn, root, first.pid());
        let server = FakeServer::start(false, true, &["NO DEBE APARECER"]);
        let wav = dir.join("scenario.wav");
        let mut timeline = Timeline::new();
        timeline.room(800);
        timeline.say("hey dilo", Lang::Es, 175);
        timeline.room(500);
        timeline.say("dictado", Lang::Es, 150);
        timeline.room(1000);
        timeline.say("hola mundo", Lang::Es, 150);
        timeline.room(4000);
        timeline.write(&wav);
        let stderr = dir.join("dilo.stderr");
        let mut dilo = spawn_dilo(
            &display.name,
            &runtime,
            &config_home,
            &DiloOptions {
                wav: &wav,
                base_url: &server.base_url,
                key: Some(DUMMY_KEY),
                cap: None,
                state_home: &state_home,
                stderr: &stderr,
            },
        );
        socket_ready(&socket_path);
        assert!(
            server.wait(|ctl| ctl.post_visible >= 1, Duration::from_secs(15)),
            "held transcription request did not arrive"
        );
        let second_window = find_window_by_pid(&conn, root, second.pid()).expect("second window");
        activate_window(&conn, root, second_window);
        wait_window_active(&conn, root, second_window);
        server.release_post();
        assert!(
            server.wait(|ctl| ctl.post_done >= 1, Duration::from_secs(5)),
            "server did not finish the held response"
        );
        thread::sleep(Duration::from_millis(700));
        assert_eq!(buffer_now(&log_one), "", "text was typed after focus moved");
        assert_eq!(
            buffer_now(&log_two),
            "",
            "text was typed into the new window"
        );
        stop_clean(&mut dilo);
        println!("scenario B: focus change before insertion typed nothing in either window");
        first.stop();
        second.stop();
    }

    // --- Scenario C: spoken para alone aborts a request in flight ---
    {
        let dir = temp.join("scenario-c");
        let state_home = dir.join("state");
        fs::create_dir_all(&state_home).unwrap();
        let log = dir.join("buffer.log");
        let mut fixture = start_text_app(&text_bin, &display.name, &runtime, &log);
        wait_active(&conn, root, fixture.pid());
        let server = FakeServer::start(false, true, &["nunca"]);
        let wav = dir.join("scenario.wav");
        let mut timeline = Timeline::new();
        timeline.room(800);
        timeline.say("hey dilo", Lang::Es, 175);
        timeline.room(500);
        timeline.say("dictado", Lang::Es, 150);
        timeline.room(1000);
        timeline.say("hola mundo", Lang::Es, 150);
        timeline.room(2000);
        timeline.say("para", Lang::Es, 175);
        timeline.room(3000);
        timeline.write(&wav);
        let stderr = dir.join("dilo.stderr");
        let mut dilo = spawn_dilo(
            &display.name,
            &runtime,
            &config_home,
            &DiloOptions {
                wav: &wav,
                base_url: &server.base_url,
                key: Some(DUMMY_KEY),
                cap: None,
                state_home: &state_home,
                stderr: &stderr,
            },
        );
        socket_ready(&socket_path);
        assert!(
            server.wait(|ctl| ctl.post_visible >= 1, Duration::from_secs(15)),
            "transcription request did not arrive"
        );
        assert!(
            server.wait(|ctl| ctl.post_aborted, Duration::from_secs(8)),
            "request started by dictation was not aborted by para"
        );
        assert_eq!(server.post_done(), 0, "aborted request got a response");
        thread::sleep(Duration::from_millis(500));
        assert_eq!(buffer_now(&log), "", "cancelled dictation typed text");
        assert_eq!(command_ok(&socket_path, "escribe local"), "type: ok");
        wait_buffer_exact(&log, "local", Duration::from_secs(5));
        stop_clean(&mut dilo);
        println!("scenario C: para during the request aborted it; local commands still typed");
        fixture.stop();
    }

    // --- Scenario D: cap, missing key and no network show notices; commands work ---
    {
        let dir = temp.join("scenario-d");
        let state_home = dir.join("state");
        fs::create_dir_all(&state_home).unwrap();
        let log = dir.join("buffer.log");
        let mut fixture = start_text_app(&text_bin, &display.name, &runtime, &log);
        wait_active(&conn, root, fixture.pid());
        let wav = dir.join("quiet.wav");
        let mut quiet = Timeline::new();
        quiet.room(8000);
        quiet.write(&wav);
        let mut expected = String::new();

        // Cap reached.
        let server = FakeServer::start(false, false, &[]);
        let stderr = dir.join("cap.stderr");
        let mut dilo = spawn_dilo(
            &display.name,
            &runtime,
            &config_home,
            &DiloOptions {
                wav: &wav,
                base_url: &server.base_url,
                key: Some(DUMMY_KEY),
                cap: Some("0"),
                state_home: &state_home,
                stderr: &stderr,
            },
        );
        socket_ready(&socket_path);
        assert_eq!(command_ok(&socket_path, "dictado"), "dictation: ok");
        wait_stderr(&stderr, "Dictation limit reached", Duration::from_secs(5));
        assert!(
            server.requests().is_empty(),
            "capped dictation contacted OpenRouter: {:?}",
            server.requests()
        );
        assert_eq!(buffer_now(&log), "");
        assert_eq!(command_ok(&socket_path, "escribe local_cap"), "type: ok");
        expected.push_str("local_cap");
        wait_buffer_exact(&log, &expected, Duration::from_secs(5));
        stop_clean(&mut dilo);
        drop(server);

        // Missing key.
        let server = FakeServer::start(false, false, &[]);
        let stderr = dir.join("key.stderr");
        let mut dilo = spawn_dilo(
            &display.name,
            &runtime,
            &config_home,
            &DiloOptions {
                wav: &wav,
                base_url: &server.base_url,
                key: None,
                cap: None,
                state_home: &state_home,
                stderr: &stderr,
            },
        );
        socket_ready(&socket_path);
        assert_eq!(command_ok(&socket_path, "dictado"), "dictation: ok");
        wait_stderr(&stderr, "OPENROUTER_API_KEY", Duration::from_secs(5));
        assert!(server.requests().is_empty());
        assert_eq!(command_ok(&socket_path, "escribe local_key"), "type: ok");
        expected.push_str("local_key");
        wait_buffer_exact(&log, &expected, Duration::from_secs(5));
        stop_clean(&mut dilo);
        drop(server);

        // No network: a closed local port.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let base_url = format!("http://127.0.0.1:{port}");
        let stderr = dir.join("net.stderr");
        let mut dilo = spawn_dilo(
            &display.name,
            &runtime,
            &config_home,
            &DiloOptions {
                wav: &wav,
                base_url: &base_url,
                key: Some(DUMMY_KEY),
                cap: None,
                state_home: &state_home,
                stderr: &stderr,
            },
        );
        socket_ready(&socket_path);
        assert_eq!(command_ok(&socket_path, "dictado"), "dictation: ok");
        wait_stderr(&stderr, "no network", Duration::from_secs(5));
        assert_eq!(command_ok(&socket_path, "escribe local_net"), "type: ok");
        expected.push_str("local_net");
        wait_buffer_exact(&log, &expected, Duration::from_secs(5));
        stop_clean(&mut dilo);
        println!(
            "scenario D: cap, missing key and no network notices shown; local commands kept working"
        );
        fixture.stop();
    }

    // --- Scenario E: warm-up wait stays in the upload step, not check-and-type ---
    {
        let dir = temp.join("scenario-e");
        let state_home = dir.join("state");
        fs::create_dir_all(&state_home).unwrap();
        let log = dir.join("buffer.log");
        fs::create_dir_all(&dir).unwrap();
        let mut fixture = start_text_app(&text_bin, &display.name, &runtime, &log);
        wait_active(&conn, root, fixture.pid());
        let server = FakeServer::start(true, false, &["texto lento"]);
        let wav = dir.join("scenario.wav");
        let mut timeline = Timeline::new();
        timeline.room(1000);
        timeline.say("hey dilo", Lang::Es, 175);
        timeline.room(350);
        timeline.say("dictado", Lang::Es, 150);
        timeline.room(1000);
        timeline.say("hola mundo", Lang::Es, 150);
        timeline.room(3000);
        timeline.write(&wav);
        let stderr = dir.join("dilo.stderr");
        let mut dilo = spawn_dilo(
            &display.name,
            &runtime,
            &config_home,
            &DiloOptions {
                wav: &wav,
                base_url: &server.base_url,
                key: Some(DUMMY_KEY),
                cap: None,
                state_home: &state_home,
                stderr: &stderr,
            },
        );
        socket_ready(&socket_path);
        wait_models_loaded(dilo.pid());
        assert!(
            server.wait(|ctl| ctl.warm_visible >= 1, Duration::from_secs(10)),
            "warm-up request did not arrive after activation"
        );
        // Keep the connection warming while the dictation audio is recorded.
        thread::sleep(Duration::from_millis(4000));
        server.release_warm();
        wait_buffer_at_least(&log, "texto lento", Duration::from_secs(8));
        stop_clean(&mut dilo);
        let stderr_text = fs::read_to_string(&stderr).unwrap_or_default();
        let offsets = first_dictation_audio_offsets(&stderr_text);
        let upload = metric_offset(&offsets, "UploadStart");
        let first = metric_offset(&offsets, "FirstByte");
        let done = metric_offset(&offsets, "ResponseDone");
        let action = metric_offset(&offsets, "ActionSent");
        assert!(
            first - upload >= 1000.0,
            "warm-up wait was not in the upload step: {offsets:?}"
        );
        assert!(
            action - done < 500.0,
            "warm-up wait leaked into check-and-type: {offsets:?}"
        );
        println!("scenario E: slow warm-up stays in the upload step, not check-and-type");
        fixture.stop();
    }
    println!("dictation_app_end_to_end finished");
}

fn metric_offsets(line: &str) -> Vec<(String, f64)> {
    line.split_whitespace()
        .flat_map(|token| token.split(','))
        .filter_map(|token| {
            let (name, value) = token.split_once('+')?;
            let value = value.strip_suffix("ms")?.parse().ok()?;
            Some((name.to_owned(), value))
        })
        .collect()
}

fn first_dictation_audio_offsets(stderr: &str) -> Vec<(String, f64)> {
    for line in stderr.lines() {
        if line.contains("kind=dictation_audio") && line.contains("result=ok") {
            return metric_offsets(line);
        }
    }
    panic!("no dictation_audio metrics in {stderr:?}");
}

fn metric_offset(offsets: &[(String, f64)], name: &str) -> f64 {
    offsets
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| *value)
        .unwrap_or_else(|| panic!("missing {name} in {offsets:?}"))
}
