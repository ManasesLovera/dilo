//! Herdr tab control through `herdr tab`, and detection of herdr in a terminal.
//!
//! Herdr tabs are global to a herdr session, so Dilo only acts on them when it can
//! tie the active terminal window to a herdr client. Anything ambiguous means doing
//! nothing and showing a notice.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    ffi::OsString,
    fs,
    io::Read,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::{command::Tab, core::Generation};

/// Longest a single `herdr` invocation may run before it is killed.
pub const COMMAND_TIMEOUT: Duration = Duration::from_millis(1500);
/// How often a running `herdr` command is checked for exit or cancellation.
const POLL: Duration = Duration::from_millis(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// `herdr` could not be started.
    Unavailable,
    /// `herdr` exited with a failure status.
    Failed(Option<i32>),
    /// `herdr tab list` was malformed or did not identify one focused tab.
    Protocol(&'static str),
    /// `herdr` did not finish in time and was killed.
    Timeout,
    /// A cancellation arrived before the action was applied.
    Cancelled,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("herdr is not available"),
            Self::Failed(code) => match code {
                Some(code) => write!(f, "herdr exited with status {code}"),
                None => f.write_str("herdr was terminated by a signal"),
            },
            Self::Protocol(problem) => write!(f, "herdr tab list: {problem}"),
            Self::Timeout => f.write_str("herdr timed out"),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl std::error::Error for Failure {}

/// Whether herdr is running in the active terminal window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// The window's process tree has no herdr TUI process.
    Absent,
    /// Exactly one herdr TUI process runs under the window's process.
    Active,
    /// The window cannot be tied safely to one herdr client.
    Uncertain,
}

#[derive(Deserialize)]
struct TabListEnvelope {
    result: TabListResult,
}

#[derive(Deserialize)]
struct TabListResult {
    tabs: Vec<TabEntry>,
}

#[derive(Deserialize)]
struct TabEntry {
    tab_id: String,
    workspace_id: String,
    number: u32,
    focused: bool,
}

/// Chooses the tab to act on from the JSON of `herdr tab list`.
///
/// `Ok(None)` means the focused workspace has only the focused tab, so next and
/// previous have nowhere to go. Anything ambiguous is a protocol error.
pub fn plan(list_json: &str, action: Tab) -> Result<Option<String>, Failure> {
    let envelope: TabListEnvelope =
        serde_json::from_str(list_json).map_err(|_| Failure::Protocol("invalid JSON"))?;
    let tabs = envelope.result.tabs;
    let mut focused = tabs.iter().filter(|tab| tab.focused);
    let focused = focused.next().ok_or(Failure::Protocol("no focused tab"))?;
    if tabs.iter().filter(|tab| tab.focused).count() != 1 {
        return Err(Failure::Protocol("more than one focused tab"));
    }
    if focused.workspace_id.is_empty() || focused.tab_id.is_empty() {
        return Err(Failure::Protocol("the focused tab has no id or workspace"));
    }
    let mut workspace: Vec<&TabEntry> = tabs
        .iter()
        .filter(|tab| tab.workspace_id == focused.workspace_id)
        .collect();
    workspace.sort_by_key(|tab| tab.number);
    let mut ids = BTreeSet::new();
    for tab in &workspace {
        if tab.tab_id.is_empty() {
            return Err(Failure::Protocol("a tab has no id"));
        }
        if !ids.insert(tab.tab_id.as_str()) {
            return Err(Failure::Protocol("duplicate tab id"));
        }
    }
    for pair in workspace.windows(2) {
        if pair[0].number == pair[1].number {
            return Err(Failure::Protocol("duplicate tab number"));
        }
    }
    let position = workspace
        .iter()
        .position(|tab| tab.focused)
        .ok_or(Failure::Protocol("the focused tab is not in its workspace"))?;
    match action {
        Tab::Close => Ok(Some(focused.tab_id.clone())),
        Tab::Next | Tab::Previous => {
            if workspace.len() == 1 {
                return Ok(None);
            }
            let target = match action {
                Tab::Next => (position + 1) % workspace.len(),
                Tab::Previous => (position + workspace.len() - 1) % workspace.len(),
                Tab::Close => unreachable!("handled above"),
            };
            Ok(Some(workspace[target].tab_id.clone()))
        }
    }
}

/// Runs `herdr tab list`, then focus or close inside the focused workspace.
#[derive(Clone, Debug)]
pub struct Herdr {
    program: OsString,
    timeout: Duration,
}

impl Default for Herdr {
    fn default() -> Self {
        Self {
            program: OsString::from("herdr"),
            timeout: COMMAND_TIMEOUT,
        }
    }
}

impl Herdr {
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses an explicit program instead of `herdr` from `PATH`.
    pub fn with_program(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            timeout: COMMAND_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Lists, plans and applies one tab action. Never mutates after `generation`
    /// stopped being current.
    pub fn perform(
        &self,
        action: Tab,
        generation: &Generation,
        expected_generation: u64,
    ) -> Result<(), Failure> {
        if !generation.is_current(expected_generation) {
            return Err(Failure::Cancelled);
        }
        let cancel = Some((generation, expected_generation));
        let listed = self.run(&["tab", "list"], cancel)?;
        let listed = String::from_utf8_lossy(&listed);
        let target = plan(&listed, action)?;
        let Some(target) = target else {
            return Ok(());
        };
        if !generation.is_current(expected_generation) {
            return Err(Failure::Cancelled);
        }
        let command = match action {
            Tab::Next | Tab::Previous => "focus",
            Tab::Close => "close",
        };
        self.run(&["tab", command, &target], cancel)?;
        Ok(())
    }

    fn run(&self, args: &[&str], cancel: Option<(&Generation, u64)>) -> Result<Vec<u8>, Failure> {
        if let Some((generation, expected)) = cancel
            && !generation.is_current(expected)
        {
            return Err(Failure::Cancelled);
        }
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().map_err(|_| Failure::Unavailable)?;
        let stdout = match spawn_reader("dilo-herdr-out", child.stdout.take()) {
            Ok(reader) => reader,
            Err(_) => {
                kill_group(child.id());
                let _ = child.wait();
                return Err(Failure::Unavailable);
            }
        };
        let stderr = match spawn_reader("dilo-herdr-err", child.stderr.take()) {
            Ok(reader) => reader,
            Err(_) => {
                kill_group(child.id());
                let _ = child.wait();
                return Err(Failure::Unavailable);
            }
        };
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            if let Some((generation, expected)) = cancel
                && !generation.is_current(expected)
            {
                kill_group(child.id());
                let _ = child.wait();
                return Err(Failure::Cancelled);
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(_) => {
                    kill_group(child.id());
                    let _ = child.wait();
                    return Err(Failure::Unavailable);
                }
            }
            if Instant::now() >= deadline {
                kill_group(child.id());
                let _ = child.wait();
                return Err(Failure::Timeout);
            }
            thread::sleep(POLL);
        };
        // Give the reader threads a moment to collect what the child wrote. If a
        // descendant outside the killed group still holds the pipe, returning the
        // bytes seen so far beats waiting forever.
        let stdout = stdout.finish(Duration::from_millis(200));
        let _stderr = stderr.finish(Duration::from_millis(50));
        if status.success() {
            Ok(stdout)
        } else {
            Err(Failure::Failed(status.code()))
        }
    }
}

/// Reads a child pipe into shared memory so a lingering descendant cannot block Dilo.
struct PipeReader {
    data: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
}

impl PipeReader {
    fn finish(&self, wait: Duration) -> Vec<u8> {
        let deadline = Instant::now() + wait;
        while !self.done.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        self.data
            .lock()
            .map(|data| data.clone())
            .unwrap_or_default()
    }
}

/// Drains a pipe in its own thread so the child never blocks on a full pipe buffer.
fn spawn_reader<R: Read + Send + 'static>(
    name: &str,
    pipe: Option<R>,
) -> std::io::Result<PipeReader> {
    let reader = PipeReader {
        data: Arc::new(Mutex::new(Vec::new())),
        done: Arc::new(AtomicBool::new(false)),
    };
    let data = reader.data.clone();
    let done = reader.done.clone();
    thread::Builder::new().name(name.into()).spawn(move || {
        if let Some(mut pipe) = pipe {
            let mut buf = [0u8; 4096];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut data) = data.lock() {
                            data.extend_from_slice(&buf[..n]);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
        done.store(true, Ordering::Release);
    })?;
    Ok(reader)
}

/// Kills the child's process group. The child is started with `process_group(0)`, so
/// the negative PID reaches only processes that child started.
fn kill_group(pid: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Detects whether the process tree of `window_pid` (the active terminal window's
/// `_NET_WM_PID`) runs a herdr TUI.
pub fn detect(window_pid: u32) -> Presence {
    if window_pid == 0 {
        return Presence::Uncertain;
    }
    let parents = match process_parents() {
        Ok(parents) => parents,
        Err(_) => return Presence::Uncertain,
    };
    if !parents.contains_key(&window_pid) {
        return Presence::Uncertain;
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, &parent) in &parents {
        children.entry(parent).or_default().push(pid);
    }
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from([window_pid]);
    seen.insert(window_pid);
    while let Some(pid) = queue.pop_front() {
        for &child in children.get(&pid).into_iter().flatten() {
            if seen.insert(child) {
                queue.push_back(child);
            }
        }
    }

    let mut root_comm = String::new();
    let mut herdr_clients = 0usize;
    let mut ptyxis_agents = 0usize;
    for &pid in &seen {
        let comm = match read_proc(format!("/proc/{pid}/comm"), fs::read_to_string) {
            ProcRead::Value(comm) => comm.trim().to_owned(),
            ProcRead::Vanished if pid == window_pid => return Presence::Uncertain,
            ProcRead::Vanished => continue,
            ProcRead::Denied => return Presence::Uncertain,
        };
        let cmdline = match read_proc(format!("/proc/{pid}/cmdline"), fs::read) {
            ProcRead::Value(cmdline) => cmdline,
            ProcRead::Vanished if pid == window_pid => return Presence::Uncertain,
            ProcRead::Vanished => continue,
            ProcRead::Denied => return Presence::Uncertain,
        };
        let args = parse_cmdline(&cmdline);
        if pid == window_pid {
            root_comm = comm.clone();
        }
        if comm == "ptyxis-agent" {
            ptyxis_agents += 1;
        }
        if args.is_empty() {
            continue;
        }
        let exe_name = match fs::read_link(format!("/proc/{pid}/exe")) {
            Ok(path) => path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Presence::Uncertain,
        };
        if let Some(herdr_args) = herdr_args(exe_name.as_deref(), &args)
            && is_tui_args(&herdr_args)
        {
            herdr_clients += 1;
        }
    }
    if herdr_clients == 0 {
        return Presence::Absent;
    }
    if herdr_clients > 1 || ptyxis_agents > 1 {
        return Presence::Uncertain;
    }
    // These terminals share one process across several windows without a per-window
    // agent count, so a herdr client in the tree does not prove which window shows it.
    let shared_terminal = matches!(
        root_comm.as_str(),
        "gnome-terminal-server" | "xfce4-terminal" | "konsole"
    );
    if shared_terminal {
        return Presence::Uncertain;
    }
    // Ptyxis gives each window its own ptyxis-agent under the window's ptyxis
    // process, including the shared --gapplication-service process. Exactly one
    // agent in the tree ties the single herdr TUI to this window; two agents or none
    // cannot.
    if root_comm == "ptyxis" && ptyxis_agents != 1 {
        return Presence::Uncertain;
    }
    Presence::Active
}

enum ProcRead<T> {
    Value(T),
    Vanished,
    Denied,
}

/// Reads a `/proc/<pid>/<name>` file. A vanished process is skipped; any other error
/// makes detection uncertain.
fn read_proc<T>(path: String, read: impl FnOnce(String) -> std::io::Result<T>) -> ProcRead<T> {
    match read(path) {
        Ok(value) => ProcRead::Value(value),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ProcRead::Vanished,
        Err(_) => ProcRead::Denied,
    }
}

fn process_parents() -> std::io::Result<BTreeMap<u32, u32>> {
    let mut parents = BTreeMap::new();
    for entry in fs::read_dir("/proc")? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        if let Some(parent) = parse_ppid(&stat) {
            parents.insert(pid, parent);
        }
    }
    Ok(parents)
}

/// The parent PID field of `/proc/<pid>/stat`, after the command name in parentheses.
fn parse_ppid(stat: &str) -> Option<u32> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    fields.next()?;
    fields.next()?.parse().ok()
}

fn parse_cmdline(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .take_while(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

fn is_shell(name: &str) -> bool {
    matches!(name, "sh" | "dash" | "bash" | "zsh" | "ash")
}

/// If this process is a herdr client, returns its arguments after the program name.
fn herdr_args(exe_name: Option<&str>, argv: &[String]) -> Option<Vec<String>> {
    let arg0 = argv.first().map(String::as_str);
    let arg1 = argv.get(1).map(String::as_str);
    let arg0_name = arg0
        .and_then(|arg| Path::new(arg).file_name())
        .and_then(|name| name.to_str());
    if arg0_name == Some("herdr") || exe_name == Some("herdr") {
        return Some(argv[1..].to_vec());
    }
    if let (Some(shell), Some(script)) = (arg0_name, arg1)
        && is_shell(shell)
        && Path::new(script).file_name().and_then(|name| name.to_str()) == Some("herdr")
    {
        // A script started through its shebang has the interpreter as argv[0].
        return Some(argv.get(2..).unwrap_or_default().to_vec());
    }
    None
}

/// A TUI invocation has no subcommand. One-shot commands such as `herdr tab list`
/// or `herdr server` must not count as herdr being shown in the terminal.
fn is_tui_args(args: &[String]) -> bool {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--session" | "-s" | "--machine" | "--remote" => {
                if iter.next().is_none() {
                    return false;
                }
            }
            "--help" | "-h" | "--version" | "-V" => return false,
            _ if arg.starts_with("--session=") => {}
            _ if arg.starts_with('-') => {}
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_pid_is_parsed_after_the_command_name() {
        assert_eq!(parse_ppid("123 (weird ) name) S 42 1 1 0 -1"), Some(42));
        assert_eq!(parse_ppid("not a stat line"), None);
    }

    #[test]
    fn cmdline_is_nul_separated() {
        assert_eq!(
            parse_cmdline(b"herdr\0--session\0work\0"),
            ["herdr", "--session", "work"]
        );
        assert_eq!(parse_cmdline(b"herdr\0\0ignored"), ["herdr"]);
    }

    #[test]
    fn tui_arguments_are_distinguished_from_subcommands() {
        assert!(is_tui_args(&[]));
        assert!(is_tui_args(&["--session".into(), "work".into()]));
        assert!(is_tui_args(&["--session=work".into()]));
        assert!(!is_tui_args(&["tab".into(), "list".into()]));
        assert!(!is_tui_args(&["server".into()]));
        assert!(!is_tui_args(&["--help".into()]));
    }
}
