//! End-to-end M4/M5 integration on a private Xvfb + xfwm4 session with Chrome for
//! Testing, a temporary profile and the real Dilo binary.
//!
//! Skips cleanly when Xvfb, xfwm4, dbus-run-session or Chrome for Testing is missing.
//! Never touches the user's Chrome profile or display.

use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use dilo::{
    browser::{self, Envelope, Hello},
    ipc::{self, Reply},
};
use x11rb::{
    CURRENT_TIME,
    connection::Connection as _,
    protocol::{xproto::*, xtest::ConnectionExt as _},
    rust_connection::RustConnection,
};
use xkeysym::Keysym;

const PRIVATE_ENV: &str = "DILO_CHROME_APP_PRIVATE";
const TEST_NAME: &str = "chrome_app_end_to_end";
const FIXTURE_DIR: &str = "tests/fixtures/browser";
const EXPECTED_VISIBLE: usize = 20;

#[test]
fn chrome_app_end_to_end() {
    let prerequisites = ["Xvfb", "xfwm4", "dbus-run-session"]
        .into_iter()
        .find(|tool| !available(tool));
    if let Some(tool) = prerequisites {
        eprintln!("SKIP {TEST_NAME}: {tool} is not available");
        return;
    }
    if find_chrome().is_none() {
        eprintln!("SKIP {TEST_NAME}: Chrome for Testing is not available");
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

fn available(command: &str) -> bool {
    Command::new("sh")
        .args(["-c", "command -v \"$1\" >/dev/null 2>&1", "sh", command])
        .status()
        .is_ok_and(|status| status.success())
}

fn find_chrome() -> Option<PathBuf> {
    if let Ok(path) = env::var("CHROME_FOR_TESTING") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let home = env::var_os("HOME")?;
    let path =
        PathBuf::from(home).join(".local/share/dilo/chrome-for-testing/chrome-linux64/chrome");
    path.is_file().then_some(path)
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

struct ChromeChild {
    child: Child,
}

impl ChromeChild {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stop(&mut self) {
        // Chrome was started in its own process group, so this stops all its children.
        let group = format!("-{}", self.pid());
        let _ = Command::new("kill").args(["-TERM", &group]).status();
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = Command::new("kill").args(["-KILL", &group]).status();
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Drop for ChromeChild {
    fn drop(&mut self) {
        self.stop();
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
        let dir = std::env::temp_dir().join(format!("dilo-chrome-e2e-{}", std::process::id()));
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

#[derive(Default)]
struct ReportState {
    elements: HashMap<(String, String), bool>,
    events: Vec<(String, String, String)>,
    overlay: HashMap<String, bool>,
}

fn wait_overlay(state: &Mutex<ReportState>, page: &str, shown: bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if state.lock().unwrap().overlay.get(page).copied() == Some(shown) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_click(state: &Mutex<ReportState>, page: &str, id: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if state
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|(p, ev, got)| p == page && ev == "click" && got == id)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn start_fixture_server(state: Arc<Mutex<ReportState>>) -> (u16, Arc<Mutex<bool>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(Mutex::new(false));
    let stop_bg = stop.clone();
    listener.set_nonblocking(true).unwrap();
    let fixture_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_DIR);
    thread::spawn(move || {
        while !*stop_bg.lock().unwrap() {
            match listener.accept() {
                Ok((stream, _)) => {
                    let state = state.clone();
                    let root = fixture_root.clone();
                    thread::spawn(move || handle_http(stream, &root, &state));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop)
}

fn handle_http(mut stream: TcpStream, root: &Path, state: &Mutex<ReportState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(stream) => stream,
        Err(_) => return,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/");
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }
    if method == "POST" && path == "/report" {
        let mut body = vec![0u8; content_length];
        if reader.read_exact(&mut body).is_ok()
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body)
        {
            let page = value["page"].as_str().unwrap_or("").to_owned();
            let mut st = state.lock().unwrap();
            if let Some(items) = value["elements"].as_array() {
                for item in items {
                    if let (Some(id), Some(visible)) =
                        (item["id"].as_str(), item["visible"].as_bool())
                    {
                        st.elements.insert((page.clone(), id.to_owned()), visible);
                    }
                }
            }
            if let (Some(event), Some(id)) = (value["event"].as_str(), value["id"].as_str()) {
                if event == "overlay" {
                    st.overlay.insert(page.clone(), id == "shown");
                }
                st.events.push((page, event.to_owned(), id.to_owned()));
            }
        }
        let _ = stream.write_all(
            b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }
    let (file_name, content_type) = match path {
        "/" | "/index.html" => ("index.html", "text/html; charset=utf-8"),
        "/frame.html" => ("frame.html", "text/html; charset=utf-8"),
        "/other.html" => ("other.html", "text/html; charset=utf-8"),
        "/fixture.js" => ("fixture.js", "application/javascript; charset=utf-8"),
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
    };
    let Ok(bytes) = fs::read(root.join(file_name)) else {
        let _ = stream
            .write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&bytes);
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

fn window_class(conn: &RustConnection, window: Window) -> String {
    let atom = conn
        .intern_atom(false, b"WM_CLASS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let reply = conn
        .get_property(false, window, atom, AtomEnum::STRING, 0, u32::MAX)
        .ok()
        .and_then(|cookie| cookie.reply().ok());
    reply
        .map(|reply| {
            reply
                .value
                .split(|byte| *byte == 0)
                .rfind(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

fn window_title(conn: &RustConnection, window: Window) -> String {
    let net_wm_name = conn
        .intern_atom(false, b"_NET_WM_NAME")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let utf8 = conn
        .intern_atom(false, b"UTF8_STRING")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    if let Ok(cookie) = conn.get_property(false, window, net_wm_name, utf8, 0, 1024)
        && let Ok(reply) = cookie.reply()
        && !reply.value.is_empty()
    {
        return String::from_utf8_lossy(&reply.value).into_owned();
    }
    let wm_name = conn
        .intern_atom(false, b"WM_NAME")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.get_property(false, window, wm_name, AtomEnum::STRING, 0, 1024)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| String::from_utf8_lossy(&reply.value).into_owned())
        .unwrap_or_default()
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
    reply
        .value32()
        .map(|values| values.collect())
        .unwrap_or_default()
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

fn wait_chrome_active(conn: &RustConnection, root: Window, timeout: Duration) -> Window {
    let deadline = Instant::now() + timeout;
    loop {
        let chrome = client_list(conn, root)
            .into_iter()
            .find(|window| browser::is_chrome_class(&window_class(conn, *window)));
        if let Some(window) = chrome {
            if active_window(conn, root) == Some(window) {
                return window;
            }
            activate_window(conn, root, window);
        }
        assert!(
            Instant::now() < deadline,
            "Chrome window did not become active (classes: {:?})",
            client_list(conn, root)
                .into_iter()
                .map(|window| window_class(conn, window))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(50));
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

fn tap_sym(conn: &RustConnection, root: Window, sym: u32) {
    let (code, shift) = find_key(conn, sym);
    let shift_code = shift.then(|| find_key(conn, 0xffe1).0);
    if let Some(shift_code) = shift_code {
        fake_key(conn, root, 2, shift_code);
    }
    fake_key(conn, root, 2, code);
    fake_key(conn, root, 3, code);
    if let Some(shift_code) = shift_code {
        fake_key(conn, root, 3, shift_code);
    }
    thread::sleep(Duration::from_millis(20));
}

fn focus_window(conn: &RustConnection, window: Window) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let focused = conn
            .get_input_focus()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.focus == window);
        if focused {
            return;
        }
        let _ = conn.set_input_focus(InputFocus::PARENT, window, CURRENT_TIME);
        let _ = conn.flush();
        assert!(
            Instant::now() < deadline,
            "Chrome window did not get keyboard focus"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn navigate_omnibox(conn: &RustConnection, root: Window, window: Window, url: &str) {
    // A real click inside the page gives Chrome normal focus before the shortcut.
    if let Ok(geometry) = conn.get_geometry(window).map(|c| c.reply())
        && let Ok(geometry) = geometry
        && let Ok(origin) = conn
            .translate_coordinates(window, root, 0, 0)
            .map(|c| c.reply())
        && let Ok(origin) = origin
    {
        let x = origin.dst_x.saturating_add(200).clamp(0, 1270);
        let height = i16::try_from(geometry.height).unwrap_or(i16::MAX);
        let y = (origin.dst_y + height - 80).clamp(0, 790);
        conn.xtest_fake_input(6, 0, 0, root, x, y, 0)
            .unwrap()
            .check()
            .unwrap();
        conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        conn.flush().unwrap();
        thread::sleep(Duration::from_millis(300));
    }
    let ctrl = find_key(conn, 0xffe3).0;
    let l = find_key(conn, 0x6c).0;
    fake_key(conn, root, 2, ctrl);
    fake_key(conn, root, 2, l);
    fake_key(conn, root, 3, l);
    fake_key(conn, root, 3, ctrl);
    // The omnibox opens asynchronously; wait before typing so no character is lost.
    thread::sleep(Duration::from_millis(500));
    for ch in url.chars() {
        let sym: u32 = Keysym::from_char(ch).into();
        tap_sym(conn, root, sym);
    }
    // Give Chrome time to process the last character before Enter.
    thread::sleep(Duration::from_millis(400));
    tap_sym(conn, root, 0xff0d);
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

fn request(path: &Path, phrase: &str) -> String {
    match ipc::request_command(path, phrase) {
        Ok(Reply::Ok { result }) => result,
        other => panic!("command {phrase:?} failed: {other:?}"),
    }
}

fn spawn_dilo(display: &str, runtime: &Path, config_home: &Path, stderr: &Path) -> Proc {
    let stderr = fs::File::create(stderr).expect("create stderr log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_dilo"));
    command
        .arg("run")
        .env("DISPLAY", display)
        .env("TMPDIR", runtime)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("XDG_CONFIG_HOME", config_home)
        .env("PULSE_SERVER", "unix:/nonexistent-dilo-chrome-e2e")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NO_AT_BRIDGE")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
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
    let profile = temp.join("profile");
    fs::create_dir_all(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&config_home).unwrap();
    fs::create_dir_all(&profile).unwrap();
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_dilo"));
    let extension_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("extension");
    browser::install_host_manifest(&profile.join("NativeMessagingHosts"), &bin).unwrap();
    browser::install_host_manifest(
        &config_home.join("google-chrome/NativeMessagingHosts"),
        &bin,
    )
    .unwrap();
    let chrome = find_chrome().expect("Chrome for Testing");

    let display = Display::start();
    let (conn, root) = display.connect();
    let stderr = temp.join("dilo.stderr");
    let mut dilo = spawn_dilo(&display.name, &runtime, &config_home, &stderr);
    let socket_path = ipc::command_socket_path(&runtime);
    socket_ready(&socket_path);

    // Unknown extension origins are refused and the browser socket keeps working.
    {
        let mut stranger = std::os::unix::net::UnixStream::connect(browser::socket_path(&runtime))
            .expect("browser socket");
        let hello = Envelope::new(
            None,
            Hello::Hello {
                origin: "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into(),
            },
        );
        browser::write_line(&mut stranger, &browser::encode(&hello).unwrap()).unwrap();
        let _ = stranger.shutdown(std::net::Shutdown::Both);
    }
    assert!(
        browser::Server::bind(&runtime).is_err(),
        "Dilo should own the browser socket"
    );

    let report = Arc::new(Mutex::new(ReportState::default()));
    let (port, stop_http) = start_fixture_server(report.clone());
    let url = format!("http://127.0.0.1:{port}/");
    let mut chrome_cmd = Command::new(&chrome);
    chrome_cmd
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(format!("--load-extension={}", extension_dir.display()))
        .arg(format!(
            "--disable-extensions-except={}",
            extension_dir.display()
        ))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--window-size=1280,800")
        .arg("--disable-gpu")
        .arg("--no-sandbox")
        .arg("--password-store=basic")
        .arg("--use-mock-keychain")
        .arg(&url)
        .env("DISPLAY", &display.name)
        .env("TMPDIR", &runtime)
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_CONFIG_HOME", &config_home)
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            fs::File::create(temp.join("chrome.stderr")).unwrap(),
        ))
        .process_group(0);
    let mut chrome_proc = ChromeChild {
        child: chrome_cmd.spawn().expect("spawn Chrome for Testing"),
    };
    let _chrome_window = wait_chrome_active(&conn, root, Duration::from_secs(15));

    // Wait until all fixture frames reported their elements.
    let wait_start = Instant::now();
    loop {
        let pages: HashSet<String> = {
            let st = report.lock().unwrap();
            st.elements.keys().map(|(page, _)| page.clone()).collect()
        };
        if pages.len() >= 3 || wait_start.elapsed() > Duration::from_secs(20) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    thread::sleep(Duration::from_millis(400));

    // etiquetas uses the extension when Chrome is active and connected.
    let deadline = Instant::now() + Duration::from_secs(60);
    let labels = loop {
        let reply = request(&socket_path, "etiquetas");
        if let Some(count) = reply.strip_prefix("labels: ") {
            break count.parse::<usize>().expect("label count");
        }
        assert!(
            Instant::now() < deadline,
            "extension never labeled the active Chrome tab; last reply {reply:?}; classes={:?}; active={:?}; dilo_stderr={}; chrome_stderr={}",
            client_list(&conn, root)
                .into_iter()
                .map(|window| (window, window_class(&conn, window)))
                .collect::<Vec<_>>(),
            active_window(&conn, root),
            fs::read_to_string(&stderr).unwrap_or_default(),
            fs::read_to_string(temp.join("chrome.stderr")).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(labels, EXPECTED_VISIBLE, "extension label count");
    for page in ["main", "same", "other"] {
        assert!(
            wait_overlay(&report, page, true, Duration::from_secs(3)),
            "extension overlay missing in {page}"
        );
    }

    // clic 2 activates btn-plain through the extension (not a Dilo grid click).
    assert_eq!(request(&socket_path, "clic 2"), "clicked");
    assert!(
        wait_click(&report, "main", "btn-plain", Duration::from_secs(3)),
        "btn-plain was not clicked; events={:?}",
        report.lock().unwrap().events
    );
    for page in ["main", "same", "other"] {
        assert!(
            wait_overlay(&report, page, false, Duration::from_secs(2)),
            "labels stayed after extension activation in {page}"
        );
    }

    // para clears the web labels.
    assert_eq!(
        request(&socket_path, "etiquetas"),
        format!("labels: {EXPECTED_VISIBLE}")
    );
    assert!(wait_overlay(&report, "main", true, Duration::from_secs(3)));
    assert_eq!(request(&socket_path, "para"), "stopped");
    for page in ["main", "same", "other"] {
        assert!(
            wait_overlay(&report, page, false, Duration::from_secs(3)),
            "para did not clear web labels in {page}"
        );
    }

    // A page where the extension cannot run falls back to the grid.
    let chrome_window = wait_chrome_active(&conn, root, Duration::from_secs(5));
    let mut navigated = false;
    for attempt in 0..3 {
        focus_window(&conn, chrome_window);
        navigate_omnibox(&conn, root, chrome_window, "chrome://version");
        let nav_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < nav_deadline {
            let title = window_title(&conn, chrome_window);
            if title.to_ascii_lowercase().contains("version") && !title.contains("Dilo test page") {
                navigated = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if navigated {
            break;
        }
        eprintln!(
            "chrome_app: navigation attempt {} left title {:?}",
            attempt + 1,
            window_title(&conn, chrome_window)
        );
    }
    assert!(
        navigated,
        "could not navigate Chrome to chrome://version; title {:?}",
        window_title(&conn, chrome_window)
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let reply = request(&socket_path, "etiquetas");
        if reply == "grid: 48" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "chrome:// page did not fall back to the grid; reply {reply:?}, title {:?}",
            window_title(&conn, chrome_window)
        );
        thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(request(&socket_path, "para"), "stopped");

    // Closing the browser does not affect Dilo.
    chrome_proc.stop();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(request(&socket_path, "para"), "stopped");
    stop_clean(&mut dilo);
    let log = fs::read_to_string(&stderr).unwrap_or_default();
    assert!(!log.contains("panicked"), "dilo stderr: {log}");
    assert!(
        !log.contains("browser link error") && !log.contains("message cut short"),
        "a browser socket liveness probe was logged as an error: {log}"
    );
    *stop_http.lock().unwrap() = true;
    println!(
        "chrome_app_end_to_end: extension labels/click/clear, grid fallback and browser close passed"
    );
}
