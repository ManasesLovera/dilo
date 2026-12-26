//! End-to-end browser tests on a private Xvfb with Chrome for Testing.
//!
//! Skips with a message when `Xvfb` or Chrome for Testing is missing.

use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use dilo::browser::{self, EXTENSION_ORIGIN, Envelope, Reason, Request, Response, Server};

const FIXTURE_DIR: &str = "tests/fixtures/browser";
const TEST_SAMPLES: usize = 10;

fn find_chrome() -> Option<PathBuf> {
    if let Ok(path) = env::var("CHROME_FOR_TESTING") {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }
    let home = env::var_os("HOME")?;
    let p = PathBuf::from(home).join(".local/share/dilo/chrome-for-testing/chrome-linux64/chrome");
    p.is_file().then_some(p)
}

fn has_xvfb() -> bool {
    Command::new("Xvfb")
        .arg("-help")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

struct Xvfb {
    child: Child,
    display: String,
    _dir: TempDir,
}

impl Xvfb {
    fn start() -> Self {
        let dir = TempDir::new("xvfb");
        let fd_path = dir.path.join("display");
        let fd_file = File::create(&fd_path).unwrap();
        // Keep Xvfb's displayfd on stdout via sh so we do not need unsafe fd passing.
        let child = Command::new("sh")
            .arg("-c")
            .arg("exec Xvfb -displayfd 3 -screen 0 1280x800x24 3>\"$1\"")
            .arg("sh")
            .arg(&fd_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb");
        drop(fd_file);

        let deadline = Instant::now() + Duration::from_secs(5);
        let num = loop {
            if let Ok(text) = fs::read_to_string(&fd_path) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    break trimmed.to_owned();
                }
            }
            assert!(
                Instant::now() < deadline,
                "Xvfb did not write a display number"
            );
            thread::sleep(Duration::from_millis(20));
        };
        Self {
            child,
            display: format!(":{num}"),
            _dir: dir,
        }
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let path = env::temp_dir().join(format!(
            "dilo-browser-e2e-{name}-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ProcessGuard(Child);

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct ReportState {
    /// `(page, id) -> visible`
    elements: HashMap<(String, String), bool>,
    /// `(page, event, id)`
    events: Vec<(String, String, String)>,
    /// `page -> whether Dilo's overlay is in the document`
    overlay: HashMap<String, bool>,
}

impl ReportState {
    fn overlay_events(&self, page: &str) -> Vec<String> {
        self.events
            .iter()
            .filter(|(p, event, _)| p == page && event == "overlay")
            .map(|(_, _, id)| id.clone())
            .collect()
    }
}

/// Waits until `page` reports whether Dilo's overlay is in its document.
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
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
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
        Ok(s) => s,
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
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }

    if method == "POST" && path == "/report" {
        let mut body = vec![0u8; content_length];
        if reader.read_exact(&mut body).is_ok()
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&body)
        {
            let page = val["page"].as_str().unwrap_or("").to_owned();
            let mut st = state.lock().unwrap();
            if let Some(items) = val["elements"].as_array() {
                for item in items {
                    if let (Some(id), Some(vis)) = (item["id"].as_str(), item["visible"].as_bool())
                    {
                        st.elements.insert((page.clone(), id.to_owned()), vis);
                    }
                }
            }
            if let (Some(ev), Some(id)) = (val["event"].as_str(), val["id"].as_str()) {
                if ev == "overlay" {
                    st.overlay.insert(page.clone(), id == "shown");
                }
                st.events.push((page, ev.to_owned(), id.to_owned()));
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

#[test]
fn native_host_rejects_unknown_extension_origin() {
    let bin = env!("CARGO_BIN_EXE_dilo");
    let status = Command::new(bin)
        .args([
            "native-host",
            "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
fn extension_labels_activates_clears_and_survives_browser_close() {
    if !has_xvfb() {
        eprintln!("skipping browser e2e test: Xvfb not found");
        return;
    }
    let Some(chrome) = find_chrome() else {
        eprintln!("skipping browser e2e test: Chrome for Testing not found");
        return;
    };

    let xvfb = Xvfb::start();
    let runtime = TempDir::new("runtime");
    let profile = TempDir::new("profile");
    let config_home = TempDir::new("config");
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_dilo"));
    let ext_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("extension");

    // Install manifest into the temporary profile's NativeMessagingHosts directory.
    let manifest_dir = profile.path.join("NativeMessagingHosts");
    browser::install_host_manifest(&manifest_dir, &bin).unwrap();

    let server = Server::bind(&runtime.path).unwrap();

    // Unknown origin trying to talk directly to the socket is refused and server keeps running.
    {
        let mut stranger = UnixStream::connect(server.path()).unwrap();
        let hello = Envelope::new(
            None,
            browser::Hello::Hello {
                origin: "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into(),
            },
        );
        browser::write_line(&mut stranger, &browser::encode(&hello).unwrap()).unwrap();
        assert_eq!(
            server.accept(Duration::from_secs(2)).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    let report_state = Arc::new(Mutex::new(ReportState::default()));
    let (port, stop_http) = start_fixture_server(report_state.clone());
    let url = format!("http://127.0.0.1:{port}/");

    let mut cmd = Command::new(&chrome);
    cmd.arg(format!("--user-data-dir={}", profile.path.display()))
        .arg(format!("--load-extension={}", ext_dir.display()))
        .arg(format!("--disable-extensions-except={}", ext_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--window-size=1280,800")
        .arg("--disable-gpu")
        .arg("--no-sandbox")
        .arg(&url)
        .env("DISPLAY", &xvfb.display)
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_RUNTIME_DIR", &runtime.path)
        .env("XDG_CONFIG_HOME", &config_home.path)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut chrome_proc = ProcessGuard(cmd.spawn().expect("spawn Chrome for Testing"));

    // Wait for the extension to connect through `dilo native-host`.
    let mut conn = server
        .accept(Duration::from_secs(15))
        .expect("accept error")
        .expect("extension did not connect");
    assert!(conn.is_open());

    // Wait until main, shadow, same-origin and cross-origin frames have reported their elements.
    let wait_start = Instant::now();
    loop {
        let count = {
            let st = report_state.lock().unwrap();
            st.elements
                .keys()
                .map(|(p, _)| p.as_str())
                .collect::<HashSet<_>>()
                .len()
        };
        if count >= 3 || wait_start.elapsed() > Duration::from_secs(10) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    // Give content scripts in all frames a moment to register.
    thread::sleep(Duration::from_millis(400));
    {
        let st = report_state.lock().unwrap();
        let pages: HashSet<_> = st.elements.keys().map(|(p, _)| p.as_str()).collect();
        eprintln!(
            "browser e2e: reported pages={pages:?}, total_elements={}",
            st.elements.len()
        );
    }

    // Measure label latency and inspect labeled elements.
    let mut timings_ms = Vec::new();
    let mut last_labels = Vec::new();
    let mut last_frames = Vec::new();
    for sample in 0..TEST_SAMPLES {
        let t0 = Instant::now();
        let id = conn.request(Request::Labels).unwrap();
        let reply = conn
            .wait_for(id, Duration::from_secs(5), |ev| {
                eprintln!("browser e2e: unexpected event during labels: {ev:?}");
            })
            .unwrap()
            .unwrap_or_else(|| {
                panic!(
                    "no labeled response on sample {sample} (is_open={})",
                    conn.is_open()
                )
            });
        let wall_ms = t0.elapsed().as_millis() as u32;
        match reply.body {
            Response::Labeled { ms, labels, frames } => {
                timings_ms.push(ms.max(wall_ms));
                last_labels = labels;
                last_frames = frames;
            }
            other => panic!("expected Labeled, got {other:?}"),
        }
    }
    timings_ms.sort_unstable();
    let p95 = timings_ms[(timings_ms.len() * 95 / 100).min(timings_ms.len() - 1)];

    // Expected visible elements: 11 plain + 3 open shadow + 3 same-origin frame + 3 cross-origin frame = 20.
    let expected_visible = 20usize;
    let actual_labeled = last_labels.len();
    let share = actual_labeled as f64 / expected_visible as f64 * 100.0;
    eprintln!(
        "browser e2e: labeled={actual_labeled}/{expected_visible} ({share:.1}%), frames={}, p95={p95}ms, samples={timings_ms:?}",
        last_frames.len()
    );
    assert_eq!(
        actual_labeled, expected_visible,
        "unexpected label count: {actual_labeled} (frames: {last_frames:?}, labels: {last_labels:?})"
    );
    // Must include top frame, same-origin iframe, and cross-origin iframe.
    assert_eq!(
        last_frames.len(),
        3,
        "expected 3 labeled frames (main, same, other), got {last_frames:?}"
    );
    // Verify numbering is contiguous starting at 1.
    for (i, label) in last_labels.iter().enumerate() {
        assert_eq!(label.n, (i + 1) as u32);
    }
    // The labels are really in the page: one overlay host per labeled frame.
    for page in ["main", "same", "other"] {
        assert!(
            wait_overlay(&report_state, page, true, Duration::from_secs(2)),
            "no overlay in page {page}"
        );
    }
    for page in ["hidden", "offscreen"] {
        assert!(
            !wait_overlay(&report_state, page, true, Duration::from_millis(100)),
            "labels drawn in page {page}"
        );
    }

    // Activate a button in the main frame, open shadow DOM, and an iframe.
    // Find label #2 (btn-plain at x=10, y=60) and verify click arrives.
    let btn_label = last_labels
        .iter()
        .find(|l| l.x == 10 && (55..=65).contains(&l.y))
        .expect("btn-plain label not found")
        .n;
    let id = conn.request(Request::Activate { n: btn_label }).unwrap();
    let reply = conn
        .wait_for(id, Duration::from_secs(5), |_| {})
        .unwrap()
        .expect("no activate response");
    assert!(matches!(reply.body, Response::Activated { ok: true, .. }));
    thread::sleep(Duration::from_millis(150));
    assert!(
        report_state
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|(p, ev, id)| p == "main" && ev == "click" && id == "btn-plain"),
        "expected click on btn-plain, events={:?}",
        report_state.lock().unwrap().events
    );

    // Re-label and activate the button inside the open shadow root (x=1020, y=10).
    let id = conn.request(Request::Labels).unwrap();
    let shadow_label = match conn
        .wait_for(id, Duration::from_secs(5), |_| {})
        .unwrap()
        .unwrap()
        .body
    {
        Response::Labeled { labels, .. } => {
            labels
                .iter()
                .find(|l| l.x == 1020 && l.y == 10)
                .expect("sh-btn label not found")
                .n
        }
        other => panic!("expected Labeled, got {other:?}"),
    };
    let id = conn.request(Request::Activate { n: shadow_label }).unwrap();
    let reply = conn
        .wait_for(id, Duration::from_secs(5), |_| {})
        .unwrap()
        .expect("no shadow activate response");
    assert!(matches!(reply.body, Response::Activated { ok: true, .. }));
    thread::sleep(Duration::from_millis(150));
    assert!(
        report_state
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|(p, ev, id)| p == "main" && ev == "click" && id == "sh-btn"),
        "expected click on shadow sh-btn, events={:?}",
        report_state.lock().unwrap().events
    );

    // Re-label and activate a button inside an iframe (frame != 0).
    let id = conn.request(Request::Labels).unwrap();
    let (iframe_first, _) = match conn
        .wait_for(id, Duration::from_secs(5), |_| {})
        .unwrap()
        .unwrap()
        .body
    {
        Response::Labeled { frames, .. } => {
            let f = frames
                .iter()
                .find(|f| f.frame != 0)
                .expect("no iframe frame");
            (f.first, f.count)
        }
        other => panic!("expected Labeled, got {other:?}"),
    };
    let id = conn.request(Request::Activate { n: iframe_first }).unwrap();
    let reply = conn
        .wait_for(id, Duration::from_secs(5), |_| {})
        .unwrap()
        .expect("no iframe activate response");
    assert!(matches!(reply.body, Response::Activated { ok: true, .. }));
    thread::sleep(Duration::from_millis(150));
    assert!(
        report_state
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|(p, ev, id)| (p == "same" || p == "other") && ev == "click" && id == "f-btn"),
        "expected click on iframe f-btn, events={:?}",
        report_state.lock().unwrap().events
    );

    // Re-label and clear explicitly; the overlay must leave every frame.
    let id = conn.request(Request::Labels).unwrap();
    let _ = conn.wait_for(id, Duration::from_secs(5), |_| {}).unwrap();
    let id = conn.request(Request::Clear).unwrap();
    let reply = conn
        .wait_for(id, Duration::from_secs(5), |_| {})
        .unwrap()
        .expect("no clear response");
    assert!(matches!(
        reply.body,
        Response::Cleared {
            reason: Reason::Request
        }
    ));
    for page in ["main", "same", "other"] {
        assert!(
            wait_overlay(&report_state, page, false, Duration::from_secs(2)),
            "overlay left in page {page} after clear"
        );
    }

    // A labels request cancelled by a clear must not leave labels behind.
    let _labels_id = conn.request(Request::Labels).unwrap();
    let clear_id = conn.request(Request::Clear).unwrap();
    let reply = conn
        .wait_for(clear_id, Duration::from_secs(5), |ev| {
            eprintln!("browser e2e: message while cancelling labels: {ev:?}");
        })
        .unwrap()
        .expect("no clear response for cancelled labels");
    assert!(matches!(
        reply.body,
        Response::Cleared {
            reason: Reason::Request
        }
    ));
    thread::sleep(Duration::from_millis(300));
    for page in ["main", "same", "other"] {
        let events = report_state.lock().unwrap().overlay_events(page);
        assert_eq!(
            events.last().map(String::as_str),
            Some("hidden"),
            "labels survived a clear in page {page}: {events:?}"
        );
    }

    // The next request still works after the cancelled one.
    let id = conn.request(Request::Labels).unwrap();
    let reply = conn
        .wait_for(id, Duration::from_secs(5), |_| {})
        .unwrap()
        .expect("no labeled response after cancelled labels");
    assert!(matches!(
        reply.body,
        Response::Labeled { ref labels, .. } if labels.len() == expected_visible
    ));
    assert!(wait_overlay(
        &report_state,
        "main",
        true,
        Duration::from_secs(2)
    ));

    // Close the browser: connection ends, server keeps listening.
    let _ = chrome_proc.0.kill();
    let _ = chrome_proc.0.wait();
    assert_eq!(conn.response(Duration::from_secs(5)).unwrap(), None);
    assert!(!conn.is_open());
    assert!(server.accept(Duration::from_millis(50)).unwrap().is_none());

    // A fresh client can still connect after Chrome closes.
    let mut again = UnixStream::connect(server.path()).unwrap();
    let hello = Envelope::new(
        None,
        browser::Hello::Hello {
            origin: EXTENSION_ORIGIN.into(),
        },
    );
    let ready = Envelope::new(
        None,
        Response::Ready {
            ext: "0.1.0".into(),
        },
    );
    browser::write_line(&mut again, &browser::encode(&hello).unwrap()).unwrap();
    browser::write_line(&mut again, &browser::encode(&ready).unwrap()).unwrap();
    assert!(server.accept(Duration::from_secs(5)).unwrap().is_some());

    *stop_http.lock().unwrap() = true;
}

#[test]
fn extension_keeps_a_frame_after_a_slow_reply_and_recovers() {
    if Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_err()
    {
        eprintln!(
            "SKIP extension_keeps_a_frame_after_a_slow_reply_and_recovers: node is not available"
        );
        return;
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new("node")
        .arg(manifest.join("tests/fixtures/extension_background_slow.js"))
        .arg(manifest.join("extension/background.js"))
        .output()
        .expect("run node extension simulation");
    assert!(
        output.status.success(),
        "background.js slow-frame simulation failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
