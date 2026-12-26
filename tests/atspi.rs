//! Real AT-SPI integration on an owned Xvfb display and private session/a11y buses.

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use dilo::labels::{
    Rect,
    atspi::{ActiveWindow, AtspiScanner, SCAN_TIMEOUT, ScanResult, ScanSource},
};
use tokio::runtime::Builder;

const PRIVATE_BUS: &str = "DILO_ATSPI_PRIVATE_SESSION";
const TEST_NAME: &str = "atspi_live_scan_and_timeout";

struct Xvfb {
    _child: OwnedChild,
    display: String,
}

struct OwnedChild(Child);

impl OwnedChild {
    fn pid(&self) -> u32 {
        self.0.id()
    }

    fn stop(mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct AppFixture {
    directory: PathBuf,
    binary: PathBuf,
}

impl AppFixture {
    fn compile() -> Self {
        let directory =
            std::env::temp_dir().join(format!("dilo-atspi-fixture-{}", std::process::id()));
        std::fs::create_dir(&directory).expect("create fixture build directory");
        let binary = directory.join("accessible-app");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/atspi_app.c");
        let flags = Command::new("pkg-config")
            .args(["--cflags", "--libs", "gtk+-3.0"])
            .output()
            .expect("query GTK 3 compiler flags");
        assert!(
            flags.status.success(),
            "GTK 3 development files are required"
        );
        let flags = String::from_utf8(flags.stdout).expect("UTF-8 compiler flags");
        let status = Command::new("cc")
            .arg(source)
            .arg("-o")
            .arg(&binary)
            .args(flags.split_whitespace())
            .status()
            .expect("compile real accessible test app");
        assert!(status.success(), "compile real accessible test app");
        Self { directory, binary }
    }
}

impl Drop for AppFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn atspi_live_scan_and_timeout() {
    if !available("Xvfb") || !available("dbus-run-session") || !available("cc") || !gtk3_available()
    {
        eprintln!(
            "SKIP atspi_live_scan_and_timeout: Xvfb, dbus-run-session, a C compiler and GTK 3 development files are required"
        );
        return;
    }
    if std::env::var_os(PRIVATE_BUS).is_none() {
        let status = Command::new("dbus-run-session")
            .arg("--")
            .arg(std::env::current_exe().expect("integration test executable"))
            .arg(TEST_NAME)
            .arg("--exact")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env(PRIVATE_BUS, "1")
            .env_remove("NO_AT_BRIDGE")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE")
            .status()
            .expect("start private D-Bus session");
        assert!(status.success(), "private AT-SPI integration test failed");
        return;
    }

    run_private_test();
}

fn run_private_test() {
    let display = start_xvfb();
    let fixture = AppFixture::compile();
    let runtime = Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .expect("current-thread Tokio runtime");
    let mut scanner = runtime
        .block_on(AtspiScanner::connect())
        .expect("connect to private accessibility bus");

    let app = start_app(&fixture.binary, &display.display, "");
    let window = active_window(app.pid());
    let found = scan_until(&runtime, &mut scanner, &window);
    assert!(!found.timed_out, "real app did not complete its first scan");

    // Let startup focus/cache signals settle, then measure an explicit cold query
    // followed immediately by an event-maintained warm hit.
    runtime.block_on(async { tokio::time::sleep(Duration::from_millis(100)).await });
    scanner.invalidate();
    let cold = runtime.block_on(scanner.scan(window.clone()));
    assert!(
        !cold.timed_out,
        "real app cold scan timed out: {:?}",
        cold.error
    );
    assert_eq!(cold.labels.len(), 2, "test app exposes exactly two buttons");
    let warm = runtime.block_on(scanner.scan(window.clone()));
    assert_eq!(warm.source, ScanSource::Warm, "second scan was not warm");
    assert!(!warm.timed_out);
    assert_eq!(warm.labels, cold.labels);
    println!(
        "AT-SPI measured cold scan: {:.3} ms; warm scan: {:.3} ms; labels: {}",
        milliseconds(cold.elapsed),
        milliseconds(warm.elapsed),
        cold.labels.len()
    );
    app.stop();

    let dynamic = start_app(&fixture.binary, &display.display, "--dynamic");
    let dynamic_window = active_window(dynamic.pid());
    let before = scan_until(&runtime, &mut scanner, &dynamic_window);
    assert_eq!(before.labels.len(), 1, "dynamic app starts with one button");
    runtime.block_on(async { tokio::time::sleep(Duration::from_millis(700)).await });
    scanner.invalidate();
    let after = runtime.block_on(scanner.scan(dynamic_window));
    assert!(
        !after.timed_out,
        "dynamic scan timed out: {:?}",
        after.error
    );
    assert_eq!(
        after.labels.len(),
        2,
        "Collection must find a control missing from a stale Cache.GetItems"
    );
    dynamic.stop();

    let menus = start_app(&fixture.binary, &display.display, "--menus");
    let menus_window = active_window(menus.pid());
    let found = scan_until(&runtime, &mut scanner, &menus_window);
    assert_eq!(
        found.labels.len(),
        3,
        "File/Edit Role::Menu entries and the button must all be labelled"
    );
    menus.stop();

    let noisy = start_app(&fixture.binary, &display.display, "--noisy");
    let noisy_window = active_window(noisy.pid());
    let found = scan_until(&runtime, &mut scanner, &noisy_window);
    assert_eq!(found.labels.len(), 3);
    runtime.block_on(async { tokio::time::sleep(Duration::from_secs(3)).await });
    for _ in 0..3 {
        scanner.invalidate();
        let result = runtime.block_on(scanner.scan(noisy_window.clone()));
        assert!(
            !result.timed_out,
            "noisy target timed out: {:?}",
            result.error
        );
        assert_eq!(result.labels.len(), 3);
    }
    noisy.stop();

    let background_noise = start_app(&fixture.binary, &display.display, "--noisy");
    let noise_window = active_window(background_noise.pid());
    let found = scan_until(&runtime, &mut scanner, &noise_window);
    assert_eq!(found.labels.len(), 3);
    let quiet = start_app(&fixture.binary, &display.display, "");
    let quiet_window = active_window(quiet.pid());
    let found = scan_until(&runtime, &mut scanner, &quiet_window);
    assert_eq!(found.labels.len(), 2);
    runtime.block_on(async { tokio::time::sleep(Duration::from_secs(3)).await });
    for _ in 0..3 {
        scanner.invalidate();
        let result = runtime.block_on(scanner.scan(quiet_window.clone()));
        assert!(
            !result.timed_out,
            "unrelated noisy app stalled quiet scan: {:?}",
            result.error
        );
        assert_eq!(result.labels.len(), 2);
    }
    quiet.stop();
    background_noise.stop();

    // Register another real app first, then freeze only that owned process. The
    // registry and both buses remain responsive, so this specifically exercises
    // the unresponsive application's bulk Cache.GetItems call.
    let frozen = start_app(&fixture.binary, &display.display, "");
    let frozen_window = active_window(frozen.pid());
    let found = scan_until(&runtime, &mut scanner, &frozen_window);
    assert!(
        !found.labels.is_empty(),
        "frozen-test app was not registered"
    );
    signal(frozen.pid(), "-STOP");
    scanner.invalidate();
    let started = Instant::now();
    let timed_out = runtime.block_on(scanner.scan(frozen_window));
    let wall_time = started.elapsed();
    assert!(
        timed_out.timed_out,
        "SIGSTOPped app did not hit the deadline"
    );
    assert!(timed_out.labels.is_empty());
    assert!(wall_time >= Duration::from_millis(100), "{wall_time:?}");
    assert!(
        wall_time < Duration::from_millis(200),
        "120 ms hard scan deadline took {wall_time:?}"
    );
    println!(
        "AT-SPI frozen-app scan: {:.3} ms (deadline {} ms), timed out: {}",
        milliseconds(wall_time),
        SCAN_TIMEOUT.as_millis(),
        timed_out.timed_out
    );
    signal(frozen.pid(), "-CONT");
    frozen.stop();
}

fn scan_until(
    runtime: &tokio::runtime::Runtime,
    scanner: &mut AtspiScanner,
    window: &ActiveWindow,
) -> ScanResult {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let result = runtime.block_on(scanner.scan(window.clone()));
        if !result.labels.is_empty() {
            return result;
        }
        assert!(
            Instant::now() < deadline,
            "accessible app did not appear: {:?}",
            result.error
        );
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(40)).await });
    }
}

fn active_window(pid: u32) -> ActiveWindow {
    ActiveWindow {
        pid,
        class: "dilo-atspi-test".to_owned(),
        geometry: Rect {
            x: 40,
            y: 60,
            width: 800,
            height: 600,
        },
        surface: None,
    }
}

fn start_app(binary: &Path, display: &str, mode: &str) -> OwnedChild {
    let mut command = Command::new(binary);
    if !mode.is_empty() {
        command.arg(mode);
    }
    let child = command
        .env("DISPLAY", display)
        .env("GDK_BACKEND", "x11")
        .env("GTK_MODULES", "gail:atk-bridge")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NO_AT_BRIDGE")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start owned accessible app");
    OwnedChild(child)
}

fn start_xvfb() -> Xvfb {
    let mut child = Command::new("Xvfb")
        .args([
            "-displayfd",
            "1",
            "-screen",
            "0",
            "1024x768x24",
            "-nolisten",
            "tcp",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start private Xvfb");
    let stdout = child.stdout.take().expect("Xvfb displayfd output");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read Xvfb display number");
    let number = line.trim();
    assert!(!number.is_empty(), "Xvfb did not provide a display number");
    Xvfb {
        _child: OwnedChild(child),
        display: format!(":{number}"),
    }
}

fn signal(pid: u32, signal: &str) {
    let status = Command::new("kill")
        .arg(signal)
        .arg(pid.to_string())
        .status()
        .expect("signal owned app");
    assert!(
        status.success(),
        "failed to send {signal} to owned PID {pid}"
    );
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

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}
