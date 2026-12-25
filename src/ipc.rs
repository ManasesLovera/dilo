//! The private Unix socket that carries commands from `dilo cmd` to `dilo run`.
//!
//! The socket lives in `$XDG_RUNTIME_DIR/dilo/command.sock`, inside a mode 0700
//! directory and with mode 0600 on the socket itself, so only the user can send
//! commands. Messages are one JSON line each way. Spoken text is never logged.

use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::{
        fs::{DirBuilderExt as _, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

/// Name of the socket file inside `$XDG_RUNTIME_DIR/dilo/`.
pub const SOCKET_NAME: &str = "command.sock";

/// Largest request or reply line accepted.
pub const MAX_LINE: usize = 8192;

/// Time `dilo cmd` waits for the running instance.
pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub command: String,
    /// Open the typed-command box instead of running a command.
    #[serde(default)]
    pub open_box: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Reply {
    Ok { result: String },
    Error { message: String },
}

/// `$XDG_RUNTIME_DIR`, which must be set to an absolute path.
pub fn runtime_dir() -> io::Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set"))?;
    Ok(dir)
}

pub fn command_socket_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("dilo").join(SOCKET_NAME)
}

/// Binds the command socket. A second Dilo fails with `AddrInUse` while the
/// first is listening; a stale socket left by a crash is replaced.
pub fn bind_command_socket(runtime_dir: &Path) -> io::Result<UnixListener> {
    let dir = runtime_dir.join("dilo");
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
    }
    let path = dir.join(SOCKET_NAME);
    if path.exists() {
        if UnixStream::connect(&path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another Dilo is already running",
            ));
        }
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Sends one command to the running instance and reads its reply.
pub fn request_command(path: &Path, command: &str) -> io::Result<Reply> {
    let stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    send_request(
        stream,
        Request {
            command: command.to_owned(),
            open_box: false,
        },
    )
}

/// Asks the running instance to open the typed-command box.
pub fn request_box(path: &Path) -> io::Result<Reply> {
    let stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    send_request(
        stream,
        Request {
            command: String::new(),
            open_box: true,
        },
    )
}

fn send_request(mut stream: UnixStream, request: Request) -> io::Result<Reply> {
    let mut line = serde_json::to_vec(&request)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    let read = reader.read_line(&mut reply)?;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "dilo closed the connection without a reply",
        ));
    }
    serde_json::from_str(&reply).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Encodes one protocol line, including its newline.
pub fn encode_line<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    line.push(b'\n');
    Ok(line)
}
