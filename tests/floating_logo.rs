//! Floating logo widget acceptance on a private Xvfb + xfwm4 (no compositor) and a
//! private D-Bus session. It never connects to an ambient display or uses a
//! microphone: synthetic speech replays through `DILO_FAKE_WAV`, and cloud
//! dictation talks to a local fake server.

use std::{
    fs,
    io::{self, BufRead as _, Read as _, Write as _},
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
    labels::Rect,
    logo,
    widget::WidgetStatus,
    x11::widget::{origin_on, size},
};
use x11rb::{
    connection::Connection as _,
    protocol::{shape::ConnectionExt as _, xproto::*, xtest::ConnectionExt as _},
    rust_connection::RustConnection,
};

#[path = "common/mod.rs"]
mod common;

const PRIVATE_ENV: &str = "DILO_FLOATING_LOGO_PRIVATE";
const TEST_NAME: &str = "floating_logo_acceptance";
const FPS: usize = 16_000;
const SCREEN_W: u16 = 1280;
const SCREEN_H: u16 = 800;
const SCALE: u32 = 2;
const BG: [u8; 3] = [240, 242, 245];
const DUMMY_KEY: &str = "sk-or-v1-DUMMY_SECRET_KEY_FLOATING_LOGO";
const SCREENSHOTS_ENV: &str = "DILO_FLOATING_LOGO_SCREENSHOTS";
const MOTION_NOTIFY: u8 = 6;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const SHOTS: [&str; 3] = ["idle.png", "listening.png", "dictating.png"];

#[test]
fn floating_logo_acceptance() {
    let prerequisites = [
        "Xvfb",
        "xfwm4",
        "dbus-run-session",
        "cc",
        "pkg-config",
        "espeak-ng",
        "ffmpeg",
        "import",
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
        assert!(status.success(), "private floating logo test failed");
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
        let base = if Path::new("/var/tmp").is_dir() {
            PathBuf::from("/var/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!("dilo-floating-logo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("keeping temp directory {}", self.0.display());
            return;
        }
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

fn compile_fixture(temp: &Path) -> PathBuf {
    let dir = temp.join("fixture-build");
    fs::create_dir_all(&dir).expect("create fixture directory");
    let compiler_tmp = temp.join("cc-tmp");
    fs::create_dir_all(&compiler_tmp).expect("create compiler temp dir");
    let binary = dir.join("floating-logo-app");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/floating_logo_app.c");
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
        .expect("compile floating logo fixture");
    assert!(status.success(), "compile floating logo fixture");
    binary
}

fn start_fixture(
    binary: &Path,
    display: &Display,
    runtime: &Path,
    log: &Path,
    args: &[&str],
) -> Proc {
    let _ = fs::write(log, "");
    let mut command = Command::new(binary);
    command
        .args(args)
        .env("DISPLAY", &display.name)
        .env("TMPDIR", runtime)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("GDK_BACKEND", "x11")
        .env("GTK_MODULES", "gail:atk-bridge")
        .env("DILO_TEST_LOG", log)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NO_AT_BRIDGE")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_TYPE")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    Proc::spawn(&mut command, "floating logo target")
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
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(window) = find_window_by_pid(conn, root, pid) {
            if active_window(conn, root) == Some(window) {
                thread::sleep(Duration::from_millis(150));
                return window;
            }
            activate_window(conn, root, window);
        }
        assert!(
            Instant::now() < deadline,
            "fixture process {pid} did not become the active window"
        );
        thread::sleep(Duration::from_millis(30));
    }
}

fn input_focus(conn: &RustConnection) -> Window {
    conn.get_input_focus().unwrap().reply().unwrap().focus
}

fn root_geometry(conn: &RustConnection, window: Window) -> (i32, i32, u16, u16) {
    let geom = conn.get_geometry(window).unwrap().reply().unwrap();
    let translated = conn
        .translate_coordinates(window, conn.setup().roots[0].root, 0, 0)
        .unwrap()
        .reply()
        .unwrap();
    (
        i32::from(translated.dst_x),
        i32::from(translated.dst_y),
        geom.width,
        geom.height,
    )
}

fn wait_widget_window(
    conn: &RustConnection,
    root: Window,
    width: u16,
    height: u16,
    x: i32,
    y: i32,
) -> Window {
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let tree = conn.query_tree(root).unwrap().reply().unwrap();
        for &child in &tree.children {
            if let Ok(geom) = conn.get_geometry(child).unwrap().reply()
                && let Ok(attrs) = conn.get_window_attributes(child).unwrap().reply()
                && geom.depth == 32
                && geom.width == width
                && geom.height == height
                && i32::from(geom.x) == x
                && i32::from(geom.y) == y
                && attrs.override_redirect
                && attrs.map_state == MapState::VIEWABLE
            {
                return child;
            }
        }
        assert!(
            Instant::now() < deadline,
            "floating logo window {width}x{height} at ({x},{y}) did not appear"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

struct Screenshot {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    data: Vec<u8>,
}

impl Screenshot {
    fn pixel(&self, gx: i32, gy: i32) -> [u8; 3] {
        let ix = usize::try_from(gx - self.x).expect("pixel inside capture");
        let iy = usize::try_from(gy - self.y).expect("pixel inside capture");
        assert!(ix < self.width as usize && iy < self.height as usize);
        let offset = (iy * self.width as usize + ix) * 4;
        [
            self.data[offset + 2],
            self.data[offset + 1],
            self.data[offset],
        ]
    }
}

fn capture(
    conn: &RustConnection,
    root: Window,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Screenshot {
    let reply = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            root,
            i16::try_from(x).unwrap(),
            i16::try_from(y).unwrap(),
            u16::try_from(width).unwrap(),
            u16::try_from(height).unwrap(),
            u32::MAX,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        reply.data.len(),
        (width * height * 4) as usize,
        "root capture stride for {width}x{height}"
    );
    Screenshot {
        x,
        y,
        width,
        height,
        data: reply.data,
    }
}

fn click(conn: &RustConnection, root: Window, x: i32, y: i32) {
    conn.xtest_fake_input(
        MOTION_NOTIFY,
        0,
        0,
        root,
        i16::try_from(x).unwrap(),
        i16::try_from(y).unwrap(),
        0,
    )
    .unwrap()
    .check()
    .unwrap();
    conn.xtest_fake_input(BUTTON_PRESS, 1, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    conn.xtest_fake_input(BUTTON_RELEASE, 1, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
    let _ = conn.get_input_focus().unwrap().reply().unwrap();
}

fn assert_logo_pixels(screen: &Screenshot, logo_x: i32, logo_y: i32, scale: u32) {
    let scale = scale as i32;
    for sy in 0..logo::SIZE {
        for sx in 0..logo::SIZE {
            let rgba = logo::pixel_rgba(sx, sy).expect("logo pixel");
            let expected = if rgba[3] == 0 {
                BG
            } else {
                [rgba[0], rgba[1], rgba[2]]
            };
            for dy in 0..scale {
                for dx in 0..scale {
                    let px = logo_x + sx as i32 * scale + dx;
                    let py = logo_y + sy as i32 * scale + dy;
                    let actual = screen.pixel(px, py);
                    assert_eq!(
                        actual, expected,
                        "logo pixel ({sx},{sy}) sub ({dx},{dy}) at screen ({px},{py})"
                    );
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct PillView {
    stop_x: i32,
    stop_y: i32,
    signature: u64,
    text_pixels: usize,
}

fn near_stop(color: [u8; 3]) -> bool {
    (200..=245).contains(&color[0])
        && (45..=105).contains(&color[1])
        && (50..=110).contains(&color[2])
}

fn near_pill(color: [u8; 3]) -> bool {
    (60..=90).contains(&color[0]) && (65..=95).contains(&color[1]) && (75..=105).contains(&color[2])
}

fn white_text(color: [u8; 3]) -> bool {
    color[0] >= 190 && color[1] >= 190 && color[2] >= 190
}

fn analyze_pill(screen: &Screenshot, rect: Rect) -> Option<PillView> {
    let top = rect.y + logo::SIZE as i32 * SCALE as i32 + 2;
    let right = rect.x + rect.width as i32;
    let bottom = rect.y + rect.height as i32;
    let (mut stop_min_x, mut stop_max_x) = (i32::MAX, i32::MIN);
    let (mut stop_min_y, mut stop_max_y) = (i32::MAX, i32::MIN);
    let mut stop_count = 0usize;
    let (mut pill_min_x, mut pill_max_x) = (i32::MAX, i32::MIN);
    let (mut pill_min_y, mut pill_max_y) = (i32::MAX, i32::MIN);
    let mut pill_count = 0usize;
    for y in top..bottom {
        for x in rect.x..right {
            let color = screen.pixel(x, y);
            if near_stop(color) {
                stop_min_x = stop_min_x.min(x);
                stop_max_x = stop_max_x.max(x);
                stop_min_y = stop_min_y.min(y);
                stop_max_y = stop_max_y.max(y);
                stop_count += 1;
            }
            if near_pill(color) {
                pill_min_x = pill_min_x.min(x);
                pill_max_x = pill_max_x.max(x);
                pill_min_y = pill_min_y.min(y);
                pill_max_y = pill_max_y.max(y);
                pill_count += 1;
            }
        }
    }
    if stop_count < 120 || pill_count < 300 {
        return None;
    }
    let stop_x = (stop_min_x + stop_max_x) / 2;
    let stop_y = (stop_min_y + stop_max_y) / 2;
    let text_right = stop_min_x - 3;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut text_pixels = 0usize;
    for y in pill_min_y..=pill_max_y {
        for x in pill_min_x..text_right {
            let color = screen.pixel(x, y);
            let bright = white_text(color);
            if bright {
                text_pixels += 1;
            }
            for byte in [color[0], color[1], color[2], u8::from(bright)] {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    Some(PillView {
        stop_x,
        stop_y,
        signature: hash,
        text_pixels,
    })
}

fn wait_pill(conn: &RustConnection, root: Window, rect: Rect) -> (Screenshot, PillView) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let shot = capture(
            conn,
            root,
            rect.x,
            rect.y,
            rect.width as i32,
            rect.height as i32,
        );
        if let Some(view) = analyze_pill(&shot, rect) {
            assert!(view.text_pixels > 20, "pill word is not drawn: {view:?}");
            return (shot, view);
        }
        assert!(
            Instant::now() < deadline,
            "pill did not appear below the logo"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_pill_changed(
    conn: &RustConnection,
    root: Window,
    rect: Rect,
    old: u64,
) -> (Screenshot, PillView) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let shot = capture(
            conn,
            root,
            rect.x,
            rect.y,
            rect.width as i32,
            rect.height as i32,
        );
        if let Some(view) = analyze_pill(&shot, rect)
            && view.signature != old
        {
            assert!(view.text_pixels > 20, "pill word is not drawn: {view:?}");
            return (shot, view);
        }
        assert!(
            Instant::now() < deadline,
            "pill word did not change from {old:#x}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until the pill stays absent for 400 ms, so queued transient Working
/// status changes from a finished command cannot be mistaken for the next state.
fn wait_settled_idle(conn: &RustConnection, root: Window, rect: Rect) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut absent_since = Instant::now();
    loop {
        let shot = capture(
            conn,
            root,
            rect.x,
            rect.y,
            rect.width as i32,
            rect.height as i32,
        );
        if analyze_pill(&shot, rect).is_some() {
            absent_since = Instant::now();
        } else if absent_since.elapsed() >= Duration::from_millis(400) {
            return;
        }
        assert!(Instant::now() < deadline, "widget did not settle into Idle");
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_idle(conn: &RustConnection, root: Window, rect: Rect) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let shot = capture(
            conn,
            root,
            rect.x,
            rect.y,
            rect.width as i32,
            rect.height as i32,
        );
        if analyze_pill(&shot, rect).is_none() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "pill did not disappear when returning to Idle"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn assert_idle_logo(screen: &Screenshot, rect: Rect, logo_x: i32, logo_y: i32) {
    assert_logo_pixels(screen, logo_x, logo_y, SCALE);
    for y in (rect.y + logo::SIZE as i32 * SCALE as i32 + 2)..(rect.y + rect.height as i32) {
        for x in rect.x..(rect.x + rect.width as i32) {
            assert_eq!(
                screen.pixel(x, y),
                BG,
                "Idle widget has a pill or black box at ({x},{y})"
            );
        }
    }
    for (x, y) in [(rect.x + 2, rect.y + 2), (rect.x + 5, rect.y + 8)] {
        assert_eq!(
            screen.pixel(x, y),
            BG,
            "transparent Idle widget pixel at ({x},{y})"
        );
    }
}

fn save_screenshot(display: &Display, name: &str) {
    let Ok(dir) = std::env::var(SCREENSHOTS_ENV) else {
        return;
    };
    let dir = PathBuf::from(dir);
    fs::create_dir_all(&dir).expect("create screenshot directory");
    let path = dir.join(name);
    let status = Command::new("import")
        .args(["-display", &display.name, "-window", "root"])
        .arg(&path)
        .status()
        .expect("run ImageMagick import");
    assert!(status.success(), "import did not save {}", path.display());
    assert!(path.is_file(), "screenshot missing: {}", path.display());
}

#[derive(Clone, Copy)]
struct DiloOptions<'a> {
    wav: &'a Path,
    base_url: &'a str,
    config: Option<&'a str>,
    state_home: &'a Path,
    stderr: &'a Path,
}

fn spawn_dilo(
    display: &Display,
    runtime: &Path,
    config_home: &Path,
    options: &DiloOptions<'_>,
) -> Proc {
    let _ = fs::remove_file(options.stderr);
    let stderr = fs::File::create(options.stderr).expect("create stderr log");
    fs::create_dir_all(config_home.join("dilo")).expect("create config dir");
    let config_path = config_home.join("dilo/config.toml");
    match options.config {
        Some(text) => fs::write(&config_path, text).expect("write config"),
        None => {
            let _ = fs::remove_file(&config_path);
        }
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_dilo"));
    command
        .arg("run")
        .env("XDG_SESSION_TYPE", "x11")
        .env("DISPLAY", &display.name)
        .env("TMPDIR", runtime)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_STATE_HOME", options.state_home)
        .env("PULSE_SERVER", "unix:/nonexistent-dilo-floating-logo")
        .env("DILO_FAKE_WAV", options.wav)
        .env("DILO_OPENROUTER_BASE_URL", options.base_url)
        .env("OPENROUTER_API_KEY", DUMMY_KEY)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NO_AT_BRIDGE")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .env_remove("DILO_DICTATION_CAP_USD")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
    Proc::spawn(&mut command, "dilo run")
}

fn stop_clean(dilo: &mut Proc) {
    dilo.signal("-TERM");
    let exit = dilo
        .wait_timeout(Duration::from_secs(20))
        .expect("dilo did not exit on SIGTERM");
    assert!(exit.success(), "dilo should exit cleanly, got {exit:?}");
}

fn count_log_matches(log: &Path, needle: &str) -> usize {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(needle))
        .count()
}

fn wait_log_count(log: &Path, needle: &str, count: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let found = count_log_matches(log, needle);
        if found >= count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "log had {found} matches for {needle:?}, expected {count}: {}",
            fs::read_to_string(log).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_log_contains(log: &Path, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let text = fs::read_to_string(log).unwrap_or_default();
        if text.lines().any(|line| line.contains(needle)) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "log did not contain {needle:?}: {text}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn socket_ready(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(40);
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

fn process_ticks(pid: u32) -> u64 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let (_, rest) = stat.split_once(')').unwrap_or_default();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields
        .get(11)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let stime: u64 = fields
        .get(12)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    utime + stime
}

fn wait_models_loaded(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while rss_kb(pid) < 240_000 {
        assert!(
            Instant::now() < deadline,
            "speech models did not load into process {pid}"
        );
        thread::sleep(Duration::from_millis(100));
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
// Local fake OpenRouter server that holds transcription requests.

#[derive(Default)]
struct ServerCtl {
    post_visible: usize,
    release_post: bool,
    requests: Vec<String>,
}

struct FakeServer {
    base_url: String,
    ctl: Arc<(Mutex<ServerCtl>, Condvar)>,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
}

impl FakeServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let ctl = Arc::new((Mutex::new(ServerCtl::default()), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let accept_ctl = ctl.clone();
        let accept_stop = stop.clone();
        let accept = thread::spawn(move || {
            while !accept_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let ctl = accept_ctl.clone();
                        let stop = accept_stop.clone();
                        thread::spawn(move || handle(stream, ctl, stop));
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
            ctl,
            stop,
            accept: Some(accept),
        }
    }

    fn requests(&self) -> Vec<String> {
        let (lock, _) = &*self.ctl;
        lock.lock().unwrap().requests.clone()
    }

    fn wait_post(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.ctl;
        let mut ctl = lock.lock().unwrap();
        loop {
            if ctl.post_visible >= 1 {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return ctl.post_visible >= 1;
            };
            let (guard, wait) = cv.wait_timeout(ctl, remaining).unwrap();
            ctl = guard;
            if wait.timed_out() {
                return ctl.post_visible >= 1;
            }
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let (lock, cv) = &*self.ctl;
        lock.lock().unwrap().release_post = true;
        cv.notify_all();
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<(String, String, usize)> {
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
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
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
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
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
    buf.drain(..header_end + content_length);
    Some((method, path, content_length))
}

fn handle(mut stream: TcpStream, ctl: Arc<(Mutex<ServerCtl>, Condvar)>, stop: Arc<AtomicBool>) {
    let _ = stream.set_nonblocking(true);
    let mut buf = Vec::new();
    let Some((method, path, _)) = read_request(&mut stream, &mut buf) else {
        return;
    };
    {
        let (lock, _) = &*ctl;
        lock.lock()
            .unwrap()
            .requests
            .push(format!("{method} {path}"));
    }
    if method == "GET" && path.ends_with("/models") {
        let body = r#"{"data":[]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
        return;
    }
    if method == "POST" && path.ends_with("/audio/transcriptions") {
        let (lock, cv) = &*ctl;
        {
            let mut state = lock.lock().unwrap();
            state.post_visible += 1;
            cv.notify_all();
            while !state.release_post && !stop.load(Ordering::Relaxed) {
                let (guard, _) = cv.wait_timeout(state, Duration::from_millis(50)).unwrap();
                state = guard;
            }
        }
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let body = r#"{"text":"hola mundo","usage":{"audio_duration_seconds":0.5,"cost":0.0001}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }
}

fn wait_fixture_geometry(conn: &RustConnection, target: Window) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if root_geometry(conn, target) == (590, 20, 100, 48) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "button fixture geometry is {:?}, expected (590, 20, 100, 48)",
            root_geometry(conn, target)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn start_button_fixture(
    binary: &Path,
    display: &Display,
    runtime: &Path,
    log: &Path,
    conn: &RustConnection,
    root: Window,
) -> (Proc, Window, Window) {
    let button = start_fixture(
        binary,
        display,
        runtime,
        log,
        &[
            "--x", "590", "--y", "20", "--w", "100", "--h", "48", "--button",
        ],
    );
    let target = wait_active(conn, root, button.pid());
    wait_fixture_geometry(conn, target);
    wait_log_contains(log, "ready 590 20", Duration::from_secs(5));
    thread::sleep(Duration::from_millis(800));
    let focus = input_focus(conn);
    (button, target, focus)
}

fn stop_pill(conn: &RustConnection, root: Window, rect: Rect, view: &PillView) {
    click(conn, root, view.stop_x, view.stop_y);
    wait_idle(conn, root, rect);
}

#[allow(clippy::too_many_arguments)]
fn working_scenario(
    display: &Display,
    conn: &RustConnection,
    root: Window,
    runtime: &Path,
    config_home: &Path,
    temp: &Path,
    state_home: &Path,
    config: Option<&str>,
    name: &str,
    rect: Rect,
    logo_x: i32,
    logo_y: i32,
    phrase: &str,
    listening_sig: u64,
    dictating_sig: u64,
    active: Window,
    focus: Window,
) {
    let server = FakeServer::start();
    let wav = temp.join(format!("{name}.wav"));
    let mut timeline = Timeline::new();
    timeline.room(8000);
    timeline.say("hola mundo", Lang::Es, 150);
    timeline.room(8000);
    timeline.write(&wav);
    let stderr = temp.join(format!("{name}.stderr"));
    let mut dilo = spawn_dilo(
        display,
        runtime,
        config_home,
        &DiloOptions {
            wav: &wav,
            base_url: &server.base_url,
            config,
            state_home,
            stderr: &stderr,
        },
    );
    let socket_path = ipc::command_socket_path(runtime);
    socket_ready(&socket_path);
    let _widget = wait_widget_window(conn, root, size(SCALE).0, size(SCALE).1, rect.x, rect.y);
    wait_models_loaded(dilo.pid());
    thread::sleep(Duration::from_millis(500));
    assert_eq!(command_ok(&socket_path, phrase), "dictation: ok");
    let (_, dictating) = wait_pill(conn, root, rect);
    assert_eq!(
        dictating.signature, dictating_sig,
        "{name}: Dictating word before speech"
    );
    let posted = server.wait_post(Duration::from_secs(25));
    if !posted {
        eprintln!(
            "DEBUG {name} requests: {:?}\nDEBUG {name} stderr:\n{}",
            server.requests(),
            fs::read_to_string(&stderr).unwrap_or_default()
        );
    }
    assert!(posted, "{name}: held transcription request did not arrive");
    let (shot, working) = wait_pill_changed(conn, root, rect, dictating_sig);
    assert_ne!(
        working.signature, listening_sig,
        "{name}: Working and Listening must show different words"
    );
    assert_ne!(
        working.signature, dictating_sig,
        "{name}: Working and Dictating must show different words"
    );
    assert!(working.text_pixels > 20);
    assert_logo_pixels(&shot, logo_x, logo_y, SCALE);
    assert_eq!(input_focus(conn), focus, "{name}: Working changed focus");
    assert_eq!(
        active_window(conn, root),
        Some(active),
        "{name}: Working changed active"
    );
    stop_pill(conn, root, rect, &working);
    assert_eq!(
        input_focus(conn),
        focus,
        "{name}: working stop changed focus"
    );
    assert_eq!(
        active_window(conn, root),
        Some(active),
        "{name}: working stop changed active"
    );
    let stderr_text = fs::read_to_string(&stderr).unwrap_or_default();
    assert!(!stderr_text.contains(DUMMY_KEY), "{name}: API key leaked");
    stop_clean(&mut dilo);
    drop(server);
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
    let fixture_bin = compile_fixture(&temp);
    let socket_path = ipc::command_socket_path(&runtime);

    let monitor = Rect {
        x: 0,
        y: 0,
        width: u32::from(SCREEN_W),
        height: u32::from(SCREEN_H),
    };
    let (widget_w, widget_h) = size(SCALE);
    assert_eq!((widget_w, widget_h), (220, 96), "default 2x widget size");
    let (widget_x, widget_y) = origin_on(monitor, SCALE);
    assert_eq!((widget_x, widget_y), (530, 12), "default 2x widget origin");
    let logo_size = logo::SIZE as i32 * SCALE as i32;
    assert_eq!(logo_size, 64);
    let logo_x = widget_x + (i32::from(widget_w) - logo_size) / 2;
    let logo_y = widget_y;
    assert_eq!((logo_x, logo_y), (608, 12));
    let rect = Rect {
        x: widget_x,
        y: widget_y,
        width: u32::from(widget_w),
        height: u32::from(widget_h),
    };

    // --- Scenario 1: Spanish, default settings, no compositor ---
    let log = temp.join("background.log");
    let mut background = start_fixture(
        &fixture_bin,
        &display,
        &runtime,
        &log,
        &["--x", "0", "--y", "0", "--w", "1280", "--h", "800"],
    );
    let background_window = wait_active(&conn, root, background.pid());
    thread::sleep(Duration::from_millis(200));

    let server = FakeServer::start();
    let wav = temp.join("spanish.wav");
    let mut timeline = Timeline::new();
    timeline.room(30_000);
    timeline.write(&wav);
    let state_home = temp.join("spanish-state");
    fs::create_dir_all(&state_home).unwrap();
    let stderr = temp.join("spanish.stderr");
    let mut dilo = spawn_dilo(
        &display,
        &runtime,
        &config_home,
        &DiloOptions {
            wav: &wav,
            base_url: &server.base_url,
            config: None,
            state_home: &state_home,
            stderr: &stderr,
        },
    );
    socket_ready(&socket_path);
    let widget = wait_widget_window(&conn, root, widget_w, widget_h, widget_x, widget_y);
    let attrs = conn.get_window_attributes(widget).unwrap().reply().unwrap();
    assert!(attrs.override_redirect, "widget must be override-redirect");
    let geom = conn.get_geometry(widget).unwrap().reply().unwrap();
    assert_eq!(geom.depth, 32, "widget must use the ARGB visual");
    assert!(
        conn.query_tree(root)
            .unwrap()
            .reply()
            .unwrap()
            .children
            .contains(&widget),
        "widget is not a root child"
    );
    assert_eq!(
        active_window(&conn, root),
        Some(background_window),
        "widget must not become the active window"
    );
    thread::sleep(Duration::from_millis(300));

    // Idle: exact logo at 2x, top center, no pill, no black box.
    let idle_screen = capture(&conn, root, 0, 0, i32::from(SCREEN_W), i32::from(SCREEN_H));
    assert_eq!(
        idle_screen.pixel(100, 300),
        BG,
        "background fixture not drawn"
    );
    assert_idle_logo(&idle_screen, rect, logo_x, logo_y);
    let shape = conn.shape_query_extents(widget).unwrap().reply().unwrap();
    assert!(shape.bounding_shaped, "SHAPE bounding region must be set");
    assert!(
        i32::from(shape.bounding_shape_extents_width) <= logo_size
            && i32::from(shape.bounding_shape_extents_height) <= logo_size,
        "without a compositor the shape must exclude transparent pixels: {:?}",
        (
            shape.bounding_shape_extents_width,
            shape.bounding_shape_extents_height
        )
    );
    save_screenshot(&display, "idle.png");

    // Click-through: transparent corner inside the widget window reaches the app.
    fs::write(&log, "").unwrap();
    click(&conn, root, widget_x + 10, widget_y + 10);
    wait_log_contains(
        &log,
        &format!("press {} {}", widget_x + 10, widget_y + 10),
        Duration::from_secs(3),
    );
    click(&conn, root, 100, 300);
    wait_log_contains(&log, "press 100 300", Duration::from_secs(3));
    assert_idle_logo(
        &capture(&conn, root, 0, 0, i32::from(SCREEN_W), i32::from(SCREEN_H)),
        rect,
        logo_x,
        logo_y,
    );

    let focus_before = input_focus(&conn);
    let active_before = active_window(&conn, root);

    // Logo click toggles Listening like Super+Space; focus stays unchanged.
    let logo_click_x = logo_x + 33;
    let logo_click_y = logo_y + 33;
    click(&conn, root, logo_click_x, logo_click_y);
    let (listening_shot, listening) = wait_pill(&conn, root, rect);
    assert!(
        listening_shot.pixel(logo_x + 33, logo_y + 33) == [255, 93, 93],
        "logo stays exact in Listening"
    );
    assert_logo_pixels(&listening_shot, logo_x, logo_y, SCALE);
    assert_eq!(input_focus(&conn), focus_before, "Listening changed focus");
    assert_eq!(
        active_window(&conn, root),
        active_before,
        "Listening changed the active window"
    );
    save_screenshot(&display, "listening.png");

    // Wheel input while the pointer rests on the widget reaches the app below,
    // in both Spanish and English.
    let scroll_line = format!("scroll down {logo_click_x} {logo_click_y}");
    fs::write(&log, "").unwrap();
    assert_eq!(command_ok(&socket_path, "baja"), "scroll: ok");
    wait_log_count(&log, &scroll_line, 1, Duration::from_secs(5));
    thread::sleep(Duration::from_millis(50));
    fs::write(&log, "").unwrap();
    assert_eq!(command_ok(&socket_path, "scroll down"), "scroll: ok");
    wait_log_count(&log, &scroll_line, 1, Duration::from_secs(5));
    assert_eq!(input_focus(&conn), focus_before, "scroll changed focus");
    assert_eq!(
        active_window(&conn, root),
        active_before,
        "scroll changed the active window"
    );

    // Transparent area inside the widget window still passes clicks in Listening.
    fs::write(&log, "").unwrap();
    click(
        &conn,
        root,
        widget_x + i32::from(widget_w) - 4,
        widget_y + i32::from(widget_h) - 4,
    );
    wait_log_contains(
        &log,
        &format!(
            "press {} {}",
            widget_x + i32::from(widget_w) - 4,
            widget_y + i32::from(widget_h) - 4
        ),
        Duration::from_secs(3),
    );

    // Stop button cancels Listening like para/stop.
    let listening_sig = listening.signature;
    stop_pill(&conn, root, rect, &listening);
    assert_eq!(input_focus(&conn), focus_before, "stop changed focus");
    assert_eq!(
        active_window(&conn, root),
        active_before,
        "stop changed active"
    );

    // Logo click from Idle starts Listening, and clicking it again cancels.
    click(&conn, root, logo_click_x, logo_click_y);
    let (_, again) = wait_pill(&conn, root, rect);
    assert_eq!(
        again.signature, listening_sig,
        "same Spanish Listening word"
    );
    click(&conn, root, logo_click_x, logo_click_y);
    wait_idle(&conn, root, rect);
    assert_idle_logo(
        &capture(&conn, root, 0, 0, i32::from(SCREEN_W), i32::from(SCREEN_H)),
        rect,
        logo_x,
        logo_y,
    );
    assert_eq!(input_focus(&conn), focus_before, "toggle changed focus");
    assert_eq!(
        active_window(&conn, root),
        active_before,
        "toggle changed active"
    );

    // Dictating shows its own Spanish word and stop cancels it.
    assert_eq!(command_ok(&socket_path, "dictado"), "dictation: ok");
    let (dictating_shot, dictating) = wait_pill(&conn, root, rect);
    assert_ne!(
        dictating.signature, listening_sig,
        "Dictating and Listening must show different words"
    );
    assert_logo_pixels(&dictating_shot, logo_x, logo_y, SCALE);
    assert_eq!(input_focus(&conn), focus_before, "Dictating changed focus");
    assert_eq!(
        active_window(&conn, root),
        active_before,
        "Dictating changed active"
    );
    save_screenshot(&display, "dictating.png");
    let dictating_sig = dictating.signature;
    stop_pill(&conn, root, rect, &dictating);
    assert_eq!(
        input_focus(&conn),
        focus_before,
        "dictating stop changed focus"
    );
    assert_eq!(
        active_window(&conn, root),
        active_before,
        "dictating stop changed active"
    );

    // Idle CPU and RSS measured over 4 seconds once the models are loaded.
    wait_models_loaded(dilo.pid());
    thread::sleep(Duration::from_secs(2));
    let ticks_before = process_ticks(dilo.pid());
    let started = Instant::now();
    thread::sleep(Duration::from_secs(4));
    let elapsed = started.elapsed();
    let ticks = process_ticks(dilo.pid()).saturating_sub(ticks_before);
    // Linux user HZ is 100.
    let cpu_percent = ticks as f64 / 100.0 / elapsed.as_secs_f64() * 100.0;
    let rss_mb = rss_kb(dilo.pid()) as f64 / 1024.0;
    println!(
        "floating logo idle CPU: {cpu_percent:.2}% of one core over {:.2}s; RSS: {rss_mb:.1} MB",
        elapsed.as_secs_f64()
    );
    assert!(cpu_percent < 5.0, "idle CPU {cpu_percent:.2}% >= 5%");
    assert!(rss_mb < 400.0, "RSS {rss_mb:.1} MB >= 400 MB");

    let stderr_text = fs::read_to_string(&stderr).unwrap_or_default();
    assert!(
        !stderr_text.contains(DUMMY_KEY),
        "API key leaked into stderr"
    );
    stop_clean(&mut dilo);
    assert_eq!(
        active_window(&conn, root),
        Some(background_window),
        "Dilo exit changed the active window"
    );
    drop(server);

    // Working in Spanish while cloud transcription is held: Trabajando.
    {
        let state_home = temp.join("spanish-working-state");
        fs::create_dir_all(&state_home).unwrap();
        activate_window(&conn, root, background_window);
        let deadline = Instant::now() + Duration::from_secs(5);
        while active_window(&conn, root) != Some(background_window) {
            assert!(
                Instant::now() < deadline,
                "background did not become active"
            );
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(100));
        let focus = input_focus(&conn);
        working_scenario(
            &display,
            &conn,
            root,
            &runtime,
            &config_home,
            &temp,
            &state_home,
            None,
            "working-es",
            rect,
            logo_x,
            logo_y,
            "dictado",
            listening_sig,
            dictating_sig,
            background_window,
            focus,
        );
    }

    // --- Scenario 2: English, label click under the widget ---
    let state_home_en = temp.join("english-state");
    fs::create_dir_all(&state_home_en).unwrap();
    let log_en = temp.join("button.log");
    let config = Some("primary_language = \"en\"\n");
    let button_bin = &fixture_bin;
    let (mut button, mut target, mut button_focus) =
        start_button_fixture(button_bin, &display, &runtime, &log_en, &conn, root);

    let server_en = FakeServer::start();
    let wav_en = temp.join("english.wav");
    let mut timeline_en = Timeline::new();
    timeline_en.room(30_000);
    timeline_en.write(&wav_en);
    let stderr_en = temp.join("english.stderr");
    let mut dilo_en = spawn_dilo(
        &display,
        &runtime,
        &config_home,
        &DiloOptions {
            wav: &wav_en,
            base_url: &server_en.base_url,
            config,
            state_home: &state_home_en,
            stderr: &stderr_en,
        },
    );
    socket_ready(&socket_path);
    let widget_en = wait_widget_window(&conn, root, widget_w, widget_h, widget_x, widget_y);
    assert_eq!(active_window(&conn, root), Some(target));
    thread::sleep(Duration::from_millis(250));
    assert_eq!(input_focus(&conn), button_focus, "startup changed focus");
    assert_eq!(
        active_window(&conn, root),
        Some(target),
        "widget must not become active"
    );

    // Labels scan finds only the app's button; clicking that label at (640,44)
    // reaches the button underneath the logo. The GTK accessibility bridge can
    // register slightly after the window maps, so retry and restart it if needed.
    let mut labels_result = String::new();
    for attempt in 0..4 {
        let _ = fs::write(&log_en, "");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            labels_result = command_ok(&socket_path, "labels");
            if labels_result == "labels: 1" || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }
        if labels_result == "labels: 1" || attempt == 3 {
            break;
        }
        button.stop();
        wait_idle(&conn, root, rect);
        let (new_button, new_target, new_focus) =
            start_button_fixture(button_bin, &display, &runtime, &log_en, &conn, root);
        button = new_button;
        target = new_target;
        button_focus = new_focus;
        thread::sleep(Duration::from_millis(300));
        assert_eq!(active_window(&conn, root), Some(target));
    }
    assert_eq!(
        labels_result, "labels: 1",
        "active app exposes only its one button; widget must not appear in label scans"
    );
    wait_settled_idle(&conn, root, rect);
    assert_eq!(command_ok(&socket_path, "click 1"), "clicked");
    wait_log_contains(&log_en, "button clicked", Duration::from_secs(5));
    assert_eq!(
        active_window(&conn, root),
        Some(target),
        "label click changed the active window"
    );
    assert_eq!(
        input_focus(&conn),
        button_focus,
        "label click changed focus"
    );
    assert_ne!(active_window(&conn, root), Some(widget_en));
    wait_settled_idle(&conn, root, rect);

    // English Listening, Dictating and Working words; stop cancels each.
    click(&conn, root, logo_click_x, logo_click_y);
    let (_, listening_en) = wait_pill(&conn, root, rect);
    assert_ne!(
        listening_en.signature, listening_sig,
        "English Listening must differ from Spanish Escuchando"
    );
    assert_eq!(input_focus(&conn), button_focus, "English Listening focus");
    assert_eq!(active_window(&conn, root), Some(target));
    stop_pill(&conn, root, rect, &listening_en);

    assert_eq!(command_ok(&socket_path, "dictation"), "dictation: ok");
    let (_, dictating_en) = wait_pill(&conn, root, rect);
    assert_ne!(
        dictating_en.signature, listening_en.signature,
        "English Dictating must differ from Listening"
    );
    assert_ne!(
        dictating_en.signature, dictating_sig,
        "English Dictating must differ from Spanish Dictando"
    );
    assert_eq!(input_focus(&conn), button_focus, "English Dictating focus");
    assert_eq!(active_window(&conn, root), Some(target));
    stop_pill(&conn, root, rect, &dictating_en);

    let listening_en_sig = listening_en.signature;
    let dictating_en_sig = dictating_en.signature;

    // Unit-level words cover both languages for every status.
    assert_eq!(WidgetStatus::Listening.word(Lang::Es), Some("Escuchando"));
    assert_eq!(WidgetStatus::Listening.word(Lang::En), Some("Listening"));
    assert_eq!(WidgetStatus::Dictating.word(Lang::Es), Some("Dictando"));
    assert_eq!(WidgetStatus::Dictating.word(Lang::En), Some("Dictating"));
    assert_eq!(WidgetStatus::Working.word(Lang::Es), Some("Trabajando"));
    assert_eq!(WidgetStatus::Working.word(Lang::En), Some("Working"));
    assert_eq!(WidgetStatus::Idle.word(Lang::Es), None);
    assert_eq!(WidgetStatus::Idle.word(Lang::En), None);

    let stderr_en_text = fs::read_to_string(&stderr_en).unwrap_or_default();
    assert!(
        !stderr_en_text.contains(DUMMY_KEY),
        "API key leaked into English stderr"
    );
    stop_clean(&mut dilo_en);
    button.stop();
    drop(server_en);

    // Working in English while cloud transcription is held: Working.
    {
        let state_home = temp.join("english-working-state");
        fs::create_dir_all(&state_home).unwrap();
        activate_window(&conn, root, background_window);
        let deadline = Instant::now() + Duration::from_secs(5);
        while active_window(&conn, root) != Some(background_window) {
            assert!(
                Instant::now() < deadline,
                "background did not become active"
            );
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(100));
        let focus = input_focus(&conn);
        working_scenario(
            &display,
            &conn,
            root,
            &runtime,
            &config_home,
            &temp,
            &state_home,
            config,
            "working-en",
            rect,
            logo_x,
            logo_y,
            "dictation",
            listening_en_sig,
            dictating_en_sig,
            background_window,
            focus,
        );
    }
    background.stop();

    for shot in SHOTS {
        if let Ok(dir) = std::env::var(SCREENSHOTS_ENV) {
            let path = PathBuf::from(dir).join(shot);
            assert!(path.is_file(), "PR screenshot missing: {}", path.display());
        }
    }
    println!("floating logo acceptance finished");
}
