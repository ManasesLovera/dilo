//! The browser link: a Unix socket server for the IO thread, the native
//! messaging relay behind `dilo native-host`, and the host manifest installer.
//!
//! ```text
//! Chrome ── stdio: u32 length + JSON ── dilo native-host ── socket: JSON + newline ── Dilo
//! ```
//!
//! Chrome starts one relay per extension connection and passes it the caller's
//! origin, `chrome-extension://<id>/`. The relay connects to the socket only
//! for the origin of the Dilo extension and repeats it in a `hello`; the server
//! closes any connection whose hello names another origin. Chrome itself runs
//! the host only for the origins in the installed manifest. The socket lives in
//! `$XDG_RUNTIME_DIR/dilo/`, mode 0700, and is mode 0600, so no other user can
//! reach it. Nothing opens a network port.
//!
//! Messages are JSON objects with `v`, the protocol version, and `type`. The
//! extension sends only numbers, rectangles and fixed reasons: never page text
//! or URLs. Requests carry an `id` that the answer repeats.
//!
//! Limits: Chrome drops a host that writes more than 1 MiB in one message, so
//! that bounds what the relay writes to it. Messages from the extension are
//! capped at 64 KiB, far above the largest answer (999 labels).

use std::{
    env, fmt,
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

/// Name of the native messaging host, as in the manifest and `connectNative`.
pub const HOST_NAME: &str = "com.manaseslovera.dilo";

/// The only origin allowed to use the relay: the Dilo extension's fixed ID.
pub const EXTENSION_ORIGIN: &str = "chrome-extension://kdchdaofgggjglobnkgpfcdfjdpcnnno/";

/// Protocol version of every message.
pub const VERSION: u8 = 1;

/// Largest message the relay may write to Chrome, which is Chrome's own limit.
pub const MAX_TO_BROWSER: usize = 1024 * 1024;

/// Largest message the relay passes on from the extension.
pub const MAX_FROM_BROWSER: usize = 64 * 1024;

/// Time to wait for the hello and the extension's `ready` after a connection.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// Exit status when the caller is not the Dilo extension.
const REFUSED: u8 = 2;

/// Exit status for wrong usage.
pub const BAD_USAGE: u8 = 2;

/// Whether an X11 window class is Chrome (any channel or Chromium build).
pub fn is_chrome_class(class: &str) -> bool {
    matches!(
        class.trim().to_ascii_lowercase().as_str(),
        "google-chrome"
            | "google-chrome-stable"
            | "google-chrome-beta"
            | "google-chrome-unstable"
            | "chromium"
            | "chromium-browser"
            | "chrome"
            | "chrome_for_testing"
            | "chromium_for_testing"
    )
}

/// Socket path within the runtime directory.
pub fn socket_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("dilo").join("browser.sock")
}

/// A message in either direction: `v`, an optional `id` and a typed body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub v: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(flatten)]
    pub body: T,
}

impl<T> Envelope<T> {
    pub fn new(id: Option<u64>, body: T) -> Self {
        Self {
            v: VERSION,
            id,
            body,
        }
    }
}

/// What Dilo asks the extension to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Answer `Pong`.
    Ping,
    /// Number the visible elements of the active tab and answer `Labeled`.
    Labels,
    /// Activate a label shown by the last `Labels`; answers `Activated`.
    Activate { n: u32 },
    /// Hide the labels and answer `Cleared`.
    Clear,
}

/// A label as drawn: its number and the visible part of its element, in CSS
/// pixels of its frame's viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Label {
    pub n: u32,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// The labels of one frame: its id and the consecutive numbers it drew.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameLabels {
    pub frame: u32,
    pub first: u32,
    pub count: u32,
}

/// Why labels disappeared. A fixed word from the extension, never page text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Scroll,
    Resize,
    Navigate,
    Hide,
    Escape,
    Tab,
    Focus,
    Close,
    /// The extension lost its connection to Dilo.
    Disconnect,
    /// Dilo asked with [`Request::Clear`].
    Request,
    #[serde(other)]
    Unknown,
}

/// What the extension reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// First message after connecting; `ext` is the extension's version.
    Ready { ext: String },
    /// Answer to [`Request::Ping`].
    Pong,
    /// Answer to [`Request::Labels`], empty when the tab has nothing to label.
    Labeled {
        /// Milliseconds from the request to the labels being painted.
        ms: u32,
        labels: Vec<Label>,
        frames: Vec<FrameLabels>,
    },
    /// The labels are gone. Sent without an `id` when the page or the user
    /// ended them, and as the answer to [`Request::Clear`].
    Cleared { reason: Reason },
    /// Answer to [`Request::Activate`]; `reason` tells why `ok` is false.
    Activated {
        n: u32,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// The relay's first line on the socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Hello {
    Hello { origin: String },
}

/// A message that is not UTF-8 JSON of this version and shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolError(pub String);

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolError {}

/// Parses one message; its version must be [`VERSION`].
pub fn decode<T: serde::de::DeserializeOwned>(line: &[u8]) -> Result<Envelope<T>, ProtocolError> {
    let envelope: Envelope<T> = serde_json::from_slice(line)
        .map_err(|error| ProtocolError(format!("bad message: {error}")))?;
    if envelope.v != VERSION {
        return Err(ProtocolError(format!(
            "unsupported message version {}",
            envelope.v
        )));
    }
    Ok(envelope)
}

/// Encodes one message as a line without its newline.
pub fn encode<T: Serialize>(message: &Envelope<T>) -> Result<Vec<u8>, ProtocolError> {
    serde_json::to_vec(message)
        .map_err(|error| ProtocolError(format!("cannot encode message: {error}")))
}

/// Reads one newline-ended line of at most `max` bytes; `Ok(None)` at a clean
/// end of input.
pub fn read_line<R: BufRead>(from: &mut R, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = from.fill_buf()?;
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(unexpected_eof())
            };
        }
        let end = available
            .iter()
            .position(|&byte| byte == b'\n')
            .unwrap_or(available.len());
        if line.len() + end > max {
            return Err(too_large());
        }
        line.extend_from_slice(&available[..end]);
        let done = end < available.len();
        from.consume(end + usize::from(done));
        if done {
            return Ok(Some(line));
        }
    }
}

/// Writes one message as a line.
pub fn write_line<W: Write>(to: &mut W, line: &[u8]) -> io::Result<()> {
    if line.contains(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "line contains a newline",
        ));
    }
    to.write_all(line)?;
    to.write_all(b"\n")
}

/// Reads one native messaging message: a little-endian `u32` length and that
/// many bytes. `Ok(None)` at a clean end of input.
pub fn read_native<R: Read>(from: &mut R, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut prefix = [0u8; 4];
    match from.read_exact(&mut prefix) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = u32::from_le_bytes(prefix) as usize;
    if length > max {
        return Err(too_large());
    }
    let mut body = vec![0u8; length];
    from.read_exact(&mut body)?;
    Ok(Some(body))
}

/// Writes one native messaging message.
pub fn write_native<W: Write>(to: &mut W, body: &[u8]) -> io::Result<()> {
    let length = u32::try_from(body.len()).map_err(|_| too_large())?;
    to.write_all(&length.to_le_bytes())?;
    to.write_all(body)
}

fn too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "message too large")
}

fn unexpected_eof() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "message cut short")
}

/// The socket server. One Dilo, any number of relays over time; the server
/// outlives every browser.
#[derive(Debug)]
pub struct Server {
    listener: UnixListener,
    path: PathBuf,
}

impl Server {
    /// Listens on [`socket_path`] under `runtime_dir`, replacing a socket left
    /// by a Dilo that has exited. Fails with `AddrInUse` while another Dilo
    /// listens there.
    pub fn bind(runtime_dir: &Path) -> io::Result<Self> {
        let path = socket_path(runtime_dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap_or(runtime_dir))?;
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                if UnixStream::connect(&path).is_ok() {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "another Dilo listens on the browser socket",
                    ));
                }
                fs::remove_file(&path)?;
                UnixListener::bind(&path)?
            }
            Err(error) => return Err(error),
        };
        // The umask may have made it wider; only this user may connect.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(Self { listener, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Waits up to `timeout` for a relay, then checks its hello and waits for
    /// the extension's `ready`. `Ok(None)` when nothing connected in time.
    /// `PermissionDenied` when the relay named another origin: the server
    /// closed it and keeps listening.
    pub fn accept(&self, timeout: Duration) -> io::Result<Option<Connection>> {
        self.listener.set_nonblocking(true)?;
        let stream = poll_accept(&self.listener, timeout);
        self.listener.set_nonblocking(false)?;
        let Some(stream) = stream? else {
            return Ok(None);
        };
        stream.set_nonblocking(false)?;
        Connection::handshake(stream).map(Some)
    }
}

fn poll_accept(listener: &UnixListener, timeout: Duration) -> io::Result<Option<UnixStream>> {
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => return Ok(Some(stream)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// One connection from a relay, after its hello and the extension's `ready`.
#[derive(Debug)]
pub struct Connection {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    closed: bool,
}

impl Connection {
    fn handshake(stream: UnixStream) -> io::Result<Self> {
        stream.set_read_timeout(Some(HELLO_TIMEOUT))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let hello: Envelope<Hello> =
            decode(&read_line(&mut reader, MAX_FROM_BROWSER)?.ok_or_else(unexpected_eof)?)
                .map_err(bad_message)?;
        let Hello::Hello { origin } = hello.body;
        if origin != EXTENSION_ORIGIN {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unknown extension origin",
            ));
        }
        let ready: Envelope<Response> =
            decode(&read_line(&mut reader, MAX_FROM_BROWSER)?.ok_or_else(unexpected_eof)?)
                .map_err(bad_message)?;
        if !matches!(ready.body, Response::Ready { .. }) {
            return Err(bad_message("expected ready"));
        }
        Ok(Self {
            reader,
            writer: stream,
            next_id: 0,
            closed: false,
        })
    }

    fn read(&mut self, timeout: Duration) -> io::Result<Option<Envelope<Response>>> {
        if self.closed {
            return Ok(None);
        }
        self.reader.get_ref().set_read_timeout(Some(timeout))?;
        let line = match read_line(&mut self.reader, MAX_FROM_BROWSER) {
            Ok(line) => line,
            Err(error) if is_timeout(&error) => return Err(error),
            // A peer that closes with unread data from us resets the socket.
            Err(error) if peer_closed(&error) => None,
            Err(error) => {
                self.closed = true;
                return Err(error);
            }
        };
        let Some(line) = line else {
            self.closed = true;
            return Ok(None);
        };
        decode(&line).map(Some).map_err(bad_message)
    }

    /// Sends a request and returns its `id`.
    pub fn request(&mut self, request: Request) -> io::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let line = encode(&Envelope::new(Some(id), request)).map_err(bad_message)?;
        write_line(&mut self.writer, &line)?;
        Ok(id)
    }

    /// Waits up to `timeout` for the next message, whatever it answers.
    /// `Ok(None)` when the relay went away; `TimedOut` when nothing came.
    pub fn response(&mut self, timeout: Duration) -> io::Result<Option<Envelope<Response>>> {
        self.read(timeout)
    }

    /// Waits up to `timeout` for the answer to request `id`, passing every
    /// other message to `on_event`. `Ok(None)` when the relay went away or
    /// nothing came in time; use [`Connection::is_open`] to tell which.
    pub fn wait_for(
        &mut self,
        id: u64,
        timeout: Duration,
        mut on_event: impl FnMut(Envelope<Response>),
    ) -> io::Result<Option<Envelope<Response>>> {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let received = match self.read(remaining) {
                Err(error) if is_timeout(&error) => return Ok(None),
                other => other?,
            };
            match received {
                Some(message) if message.id == Some(id) => return Ok(Some(message)),
                Some(event) => on_event(event),
                None => return Ok(None),
            }
        }
    }

    /// Whether the relay is still connected. Once it is not, any labels it had
    /// shown are gone.
    pub fn is_open(&self) -> bool {
        !self.closed
    }
}

fn peer_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
    )
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn bad_message(error: impl fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

/// Forwards between the browser's pipes and the socket until either side
/// closes, then shuts the socket down.
///
/// The browser-to-socket direction runs on a thread that ends when the browser
/// closes its end. When the socket closes first, this function returns without
/// waiting for that thread, so the caller can exit at once.
pub fn relay<I, O>(browser_in: I, browser_out: O, socket: UnixStream) -> io::Result<()>
where
    I: Read + Send + 'static,
    O: Write,
{
    let mut to_socket = socket.try_clone()?;
    let reader = BufReader::new(socket.try_clone()?);
    thread::spawn(move || {
        let _ = pump_in(browser_in, &mut to_socket);
        let _ = to_socket.shutdown(Shutdown::Both);
    });
    let result = pump_out(reader, browser_out);
    let _ = socket.shutdown(Shutdown::Both);
    result
}

fn pump_in<I: Read>(mut browser_in: I, socket: &mut UnixStream) -> io::Result<()> {
    while let Some(body) = read_native(&mut browser_in, MAX_FROM_BROWSER)? {
        write_line(socket, &body)?;
    }
    Ok(())
}

fn pump_out<O: Write>(mut reader: BufReader<UnixStream>, mut browser_out: O) -> io::Result<()> {
    while let Some(line) = read_line(&mut reader, MAX_TO_BROWSER)? {
        write_native(&mut browser_out, &line)?;
        browser_out.flush()?;
    }
    Ok(())
}

/// `dilo native-host <origin> [browser arguments]`, as Chrome calls it.
///
/// Exit status 2 for any origin but the Dilo extension's, 1 when Dilo is not
/// listening or the link fails, 0 when a side closed normally.
pub fn native_host(args: &[String]) -> ExitCode {
    let Some(origin) = args.first() else {
        eprintln!("dilo: native-host needs the caller's origin");
        return ExitCode::from(REFUSED);
    };
    if origin != EXTENSION_ORIGIN {
        // Not echoed: it is not ours and may be anything.
        eprintln!("dilo: native-host called by an unknown extension");
        return ExitCode::from(REFUSED);
    }
    let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR") else {
        eprintln!("dilo: XDG_RUNTIME_DIR is not set");
        return ExitCode::FAILURE;
    };
    let mut socket = match UnixStream::connect(socket_path(Path::new(&runtime_dir))) {
        Ok(socket) => socket,
        Err(_) => {
            eprintln!("dilo: Dilo is not running");
            return ExitCode::FAILURE;
        }
    };
    let hello = Envelope::new(
        None,
        Hello::Hello {
            origin: origin.clone(),
        },
    );
    let started = encode(&hello).and_then(|line| {
        write_line(&mut socket, &line).map_err(|error| ProtocolError(error.to_string()))
    });
    if let Err(error) = started {
        eprintln!("dilo: cannot reach the browser socket: {error}");
        return ExitCode::FAILURE;
    }
    match relay(io::stdin(), io::stdout(), socket) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("dilo: browser relay: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Chrome's per-user directory for native messaging hosts:
/// `$XDG_CONFIG_HOME/google-chrome/NativeMessagingHosts`, or
/// `$HOME/.config/google-chrome/NativeMessagingHosts` when `XDG_CONFIG_HOME` is
/// unset. Fails when neither variable names a directory.
pub fn default_manifest_dir() -> io::Result<PathBuf> {
    let config_home = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = env::var_os("HOME").map(PathBuf::from);
    manifest_dir(config_home.as_deref(), home.as_deref())
}

/// The directory for native messaging hosts under `config_home`, else under
/// `home/.config`. Relative values are ignored, as the XDG specification asks.
fn manifest_dir(config_home: Option<&Path>, home: Option<&Path>) -> io::Result<PathBuf> {
    let base = config_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "neither XDG_CONFIG_HOME nor HOME is set",
            )
        })?;
    Ok(base.join("google-chrome").join("NativeMessagingHosts"))
}

/// Name of the launcher script that runs `exe native-host` for Chrome.
pub const LAUNCHER_NAME: &str = "dilo-native-host";

/// The host manifest pointing at `launcher`, as Chrome reads it.
pub fn host_manifest(launcher: &Path) -> Result<String, ProtocolError> {
    let manifest = serde_json::json!({
        "name": HOST_NAME,
        "description": "Dilo voice remote control",
        "path": launcher,
        "type": "stdio",
        "allowed_origins": [EXTENSION_ORIGIN],
    });
    serde_json::to_string_pretty(&manifest)
        .map_err(|error| ProtocolError(format!("cannot write the host manifest: {error}")))
}

/// Installs the native messaging host for `exe` into `dir`: the manifest and,
/// next to it, a launcher script that adds the `native-host` argument, since
/// Chrome runs the manifest's path with only its own arguments. Both files are
/// for this user only. Returns the manifest's path.
pub fn install_host_manifest(dir: &Path, exe: &Path) -> io::Result<PathBuf> {
    // Chrome rejects a relative path in the manifest, so both are resolved.
    let dir = &absolute(dir)?;
    let exe = absolute(exe)?;
    let launcher = dir.join(LAUNCHER_NAME);
    let text = host_manifest(&launcher).map_err(bad_message)?;
    fs::create_dir_all(dir)?;
    let mut script = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(&launcher)?;
    writeln!(
        script,
        "#!/bin/sh\nexec {} native-host \"$@\"",
        shell_quote(&exe)
    )?;
    let path = dir.join(format!("{HOST_NAME}.json"));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(text.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(path)
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    std::path::absolute(path)
}

/// `path` as one word for `/bin/sh`.
fn shell_quote(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\'', "'\\''");
    format!("'{text}'")
}

/// `dilo install-native-host [--dir <directory>]`: writes the manifest into
/// Chrome's per-user directory, or the one given, and prints its path.
pub fn install_native_host(args: &[String]) -> ExitCode {
    const USAGE: &str = "usage: dilo install-native-host [--dir <directory>]";
    let mut dir = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--dir", Some(value)) => dir = Some(PathBuf::from(value)),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(BAD_USAGE);
            }
        }
    }
    let dir = match dir.map(Ok).unwrap_or_else(default_manifest_dir) {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("dilo: cannot find Chrome's config directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Ok(exe) = env::current_exe() else {
        eprintln!("dilo: cannot find my own path");
        return ExitCode::FAILURE;
    };
    match install_host_manifest(&dir, &exe) {
        Ok(path) => {
            println!("{}", path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("dilo: cannot install the native messaging host manifest: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let message = Envelope::new(
            Some(7),
            Response::Labeled {
                ms: 12,
                labels: vec![Label {
                    n: 1,
                    x: 3,
                    y: 4,
                    w: 80,
                    h: 24,
                }],
                frames: vec![FrameLabels {
                    frame: 0,
                    first: 1,
                    count: 1,
                }],
            },
        );
        let line = encode(&message).unwrap();
        assert!(!line.contains(&b'\n'));
        let back: Envelope<Response> = decode(&line).unwrap();
        assert_eq!(back, message);
    }

    #[test]
    fn wire_format_is_stable() {
        let line = encode(&Envelope::new(Some(3), Request::Activate { n: 12 })).unwrap();
        assert_eq!(line, b"{\"v\":1,\"id\":3,\"type\":\"activate\",\"n\":12}");
        let line = encode(&Envelope::new(
            None,
            Response::Cleared {
                reason: Reason::Scroll,
            },
        ))
        .unwrap();
        assert_eq!(
            line,
            b"{\"v\":1,\"type\":\"cleared\",\"reason\":\"scroll\"}"
        );
        let hello = decode::<Hello>(b"{\"v\":1,\"type\":\"hello\",\"origin\":\"x\"}").unwrap();
        assert_eq!(hello.body, Hello::Hello { origin: "x".into() });
    }

    #[test]
    fn rejects_other_versions_and_garbage() {
        assert!(decode::<Response>(b"{\"v\":2,\"type\":\"pong\"}").is_err());
        assert!(decode::<Response>(b"not json").is_err());
        assert!(decode::<Response>(b"{\"v\":1,\"type\":\"nonsense\"}").is_err());
        // Unknown reasons are kept, not dropped.
        let message: Envelope<Response> =
            decode(b"{\"v\":1,\"type\":\"cleared\",\"reason\":\"whatever\"}").unwrap();
        assert_eq!(
            message.body,
            Response::Cleared {
                reason: Reason::Unknown
            }
        );
    }

    #[test]
    fn line_limits() {
        let too_long = vec![b'x'; MAX_TO_BROWSER + 1];
        let mut input = too_long.clone();
        input.push(b'\n');
        let mut reader = BufReader::new(input.as_slice());
        assert_eq!(
            read_line(&mut reader, MAX_TO_BROWSER).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let fits = vec![b'x'; MAX_TO_BROWSER];
        let mut input = fits.clone();
        input.extend_from_slice(b"\nnext\n");
        let mut reader = BufReader::new(input.as_slice());
        assert_eq!(read_line(&mut reader, MAX_TO_BROWSER).unwrap(), Some(fits));
        assert_eq!(
            read_line(&mut reader, MAX_TO_BROWSER).unwrap(),
            Some(b"next".to_vec())
        );
        assert_eq!(read_line(&mut reader, MAX_TO_BROWSER).unwrap(), None);
        let mut reader = BufReader::new(&b"no newline"[..]);
        assert_eq!(
            read_line(&mut reader, MAX_TO_BROWSER).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn native_framing() {
        let mut bytes = Vec::new();
        write_native(&mut bytes, b"{\"v\":1}").unwrap();
        assert_eq!(bytes, b"\x07\x00\x00\x00{\"v\":1}");
        let mut input = bytes.as_slice();
        assert_eq!(
            read_native(&mut input, 16).unwrap(),
            Some(b"{\"v\":1}".to_vec())
        );
        assert_eq!(read_native(&mut input, 16).unwrap(), None);
        let mut big = 64u32.to_le_bytes().to_vec();
        big.extend([0u8; 64]);
        assert_eq!(
            read_native(&mut big.as_slice(), 16).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("dilo-browser-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Connects like the relay does: hello and `ready`.
    fn dial(path: &Path) -> BufReader<UnixStream> {
        let stream = UnixStream::connect(path).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let hello = Envelope::new(
            None,
            Hello::Hello {
                origin: EXTENSION_ORIGIN.into(),
            },
        );
        let ready = Envelope::new(
            None,
            Response::Ready {
                ext: "0.1.0".into(),
            },
        );
        write_line(&mut writer, &encode(&hello).unwrap()).unwrap();
        write_line(&mut writer, &encode(&ready).unwrap()).unwrap();
        BufReader::new(stream)
    }

    #[test]
    fn socket_is_private_and_survives_its_clients() {
        let runtime = temp_dir("socket");
        let server = Server::bind(&runtime).unwrap();
        let path = server.path().to_path_buf();
        assert_eq!(path, socket_path(&runtime));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        // A relay with another origin is refused and the server carries on.
        let mut stranger = UnixStream::connect(&path).unwrap();
        let hello = Envelope::new(
            None,
            Hello::Hello {
                origin: "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into(),
            },
        );
        write_line(&mut stranger, &encode(&hello).unwrap()).unwrap();
        let mut reader = BufReader::new(stranger);
        assert_eq!(
            server.accept(Duration::from_secs(5)).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(read_line(&mut reader, 16).unwrap(), None);

        // A proper relay, then a request and its answer.
        let mut client = dial(&path);
        let mut connection = server.accept(Duration::from_secs(5)).unwrap().unwrap();
        assert!(connection.is_open());
        let id = connection.request(Request::Ping).unwrap();
        let mut line = Vec::new();
        client.read_until(b'\n', &mut line).unwrap();
        assert_eq!(line, b"{\"v\":1,\"id\":0,\"type\":\"ping\"}\n");
        let pong = Envelope::new(Some(id), Response::Pong);
        write_line(client.get_mut(), &encode(&pong).unwrap()).unwrap();
        let reply = connection
            .wait_for(id, Duration::from_secs(5), |_| panic!("no event expected"))
            .unwrap()
            .unwrap();
        assert_eq!(reply.body, Response::Pong);

        // An unsolicited message goes to the callback, a timeout is not an error.
        let cleared = Envelope::new(
            None,
            Response::Cleared {
                reason: Reason::Scroll,
            },
        );
        write_line(client.get_mut(), &encode(&cleared).unwrap()).unwrap();
        let id = connection.request(Request::Clear).unwrap();
        let mut events = Vec::new();
        let reply = connection
            .wait_for(id, Duration::from_millis(300), |event| {
                events.push(event.body)
            })
            .unwrap();
        assert_eq!(reply, None);
        assert_eq!(
            events,
            [Response::Cleared {
                reason: Reason::Scroll
            }]
        );
        assert!(connection.is_open());

        // The browser goes away: the connection ends, the server does not.
        drop(client);
        assert_eq!(connection.response(Duration::from_secs(5)).unwrap(), None);
        assert!(!connection.is_open());
        assert_eq!(connection.response(Duration::from_millis(1)).unwrap(), None);
        assert!(server.accept(Duration::from_millis(50)).unwrap().is_none());
        drop(dial(&path));
        assert!(server.accept(Duration::from_secs(5)).unwrap().is_some());
        drop(server);
        assert!(!path.exists());
    }

    #[test]
    fn second_server_on_the_same_socket_fails() {
        let runtime = temp_dir("twice");
        let server = Server::bind(&runtime).unwrap();
        let error = Server::bind(&runtime).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        drop(server);
        // A socket left by an exited Dilo is replaced.
        drop(Server::bind(&runtime).unwrap());
        drop(Server::bind(&runtime).unwrap());
    }

    #[test]
    fn manifest_points_at_the_binary_and_the_extension() {
        let dir = temp_dir("manifest");
        let path = install_host_manifest(&dir, Path::new("/opt/dilo/bin/dilo")).unwrap();
        assert_eq!(path, dir.join("com.manaseslovera.dilo.json"));
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["name"], HOST_NAME);
        assert_eq!(value["type"], "stdio");
        assert_eq!(value["path"], dir.join(LAUNCHER_NAME).to_str().unwrap());
        assert_eq!(value["allowed_origins"][0], EXTENSION_ORIGIN);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let launcher = dir.join(LAUNCHER_NAME);
        assert_eq!(
            fs::metadata(&launcher).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::read_to_string(&launcher).unwrap(),
            "#!/bin/sh\nexec '/opt/dilo/bin/dilo' native-host \"$@\"\n"
        );
        // A relative directory is resolved before it goes into the manifest.
        let cwd = env::current_dir().unwrap();
        assert_eq!(absolute(Path::new("rel/dir")).unwrap(), cwd.join("rel/dir"));
        assert_eq!(
            absolute(Path::new("/opt/dilo")).unwrap(),
            PathBuf::from("/opt/dilo")
        );
    }

    #[test]
    fn manifest_dir_prefers_xdg_config_home_and_falls_back_to_home() {
        let dir = |config_home, home| manifest_dir(config_home, home).unwrap();
        assert_eq!(
            dir(Some(Path::new("/cfg")), Some(Path::new("/home/u"))),
            PathBuf::from("/cfg/google-chrome/NativeMessagingHosts")
        );
        assert_eq!(
            dir(None, Some(Path::new("/home/u"))),
            PathBuf::from("/home/u/.config/google-chrome/NativeMessagingHosts")
        );
        // A relative value is ignored, never resolved against the working directory.
        assert_eq!(
            dir(Some(Path::new("cfg")), Some(Path::new("/home/u"))),
            PathBuf::from("/home/u/.config/google-chrome/NativeMessagingHosts")
        );
        let error = manifest_dir(None, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let error = manifest_dir(Some(Path::new("cfg")), None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn relative_directory_gets_an_absolute_manifest_path() {
        let cwd = env::current_dir().unwrap();
        let dir = temp_dir("relative");
        // Make the temporary directory reachable through a relative path.
        let relative = if let Ok(from_root) = dir.strip_prefix(&cwd) {
            from_root.to_path_buf()
        } else {
            let mut path = PathBuf::new();
            for _ in cwd.components().skip(1) {
                path.push("..");
            }
            path.extend(dir.components().skip(1));
            path
        };
        assert!(relative.is_relative());
        let manifest = install_host_manifest(&relative, Path::new("target/debug/dilo")).unwrap();
        assert!(manifest.is_absolute());
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
        let host_path = PathBuf::from(value["path"].as_str().unwrap());
        assert!(host_path.is_absolute());
        assert_eq!(host_path.file_name().unwrap(), LAUNCHER_NAME);
        assert_eq!(
            fs::canonicalize(host_path.parent().unwrap()).unwrap(),
            fs::canonicalize(&dir).unwrap()
        );
        let script = fs::read_to_string(dir.join(LAUNCHER_NAME)).unwrap();
        let exe = script
            .strip_prefix("#!/bin/sh\nexec '")
            .and_then(|rest| rest.split("' native-host").next())
            .unwrap();
        assert!(Path::new(exe).is_absolute(), "{script}");
        assert_eq!(Path::new(exe), cwd.join("target/debug/dilo"));
    }
}
