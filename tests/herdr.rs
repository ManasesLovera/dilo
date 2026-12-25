//! Herdr tab logic against a fake `herdr` executable, plus process-tree detection.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use dilo::{
    command::Tab,
    core::Generation,
    herdr::{Failure, Herdr, Presence, detect, plan},
};

#[path = "common/fake_herdr.rs"]
mod fake_herdr;
use fake_herdr::FakeHerdr;

static NEXT: AtomicUsize = AtomicUsize::new(1);

// Scripts must not be written while another test thread is spawning a process, or
// the new process can inherit the open write handle and the exec fails as busy.
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_tests() -> MutexGuard<'static, ()> {
    TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let base = if Path::new("/var/tmp").is_dir() {
            PathBuf::from("/var/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!(
            "dilo-herdr-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct GroupProc {
    child: Child,
}

impl GroupProc {
    fn spawn_script(script: &str) -> Self {
        let child = Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn test shell");
        Self { child }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn wait_children(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let out = Command::new("ps")
                .args(["-o", "pid=", "--ppid", &self.pid().to_string()])
                .output()
                .expect("run ps");
            let lines: Vec<&str> = std::str::from_utf8(&out.stdout)
                .unwrap_or("")
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect();
            if lines.len() >= count {
                // Give the children a moment to reach their sleep/wait loop.
                thread::sleep(Duration::from_millis(120));
                return;
            }
            assert!(
                Instant::now() < deadline,
                "expected {count} children, saw {lines:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop(&mut self) {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.pid())])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = self.child.wait();
    }
}

impl Drop for GroupProc {
    fn drop(&mut self) {
        self.stop();
    }
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn wait_dead(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while pid_alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} survived cleanup");
        thread::sleep(Duration::from_millis(20));
    }
}

fn setup(tag: &str, tabs: &[(&str, &str, u32, bool)]) -> (TempDir, FakeHerdr) {
    let temp = TempDir::new(tag);
    let fake = FakeHerdr::new(&temp.0.join("bin"), tabs);
    (temp, fake)
}

#[test]
fn next_and_previous_wrap_inside_the_focused_workspace() {
    let _guard = lock_tests();
    let (_temp, fake) = setup(
        "wrap",
        &[
            ("w1", "w1:t1", 1, false),
            ("w1", "w1:t2", 2, true),
            ("w1", "w1:t3", 3, false),
            ("w2", "w2:t1", 1, false),
            ("w2", "w2:t2", 2, false),
        ],
    );
    let herdr = Herdr::with_program(fake.bin.clone());
    let generation = Generation::default();

    // Next wraps from the last tab back to the first tab of the same workspace.
    for expected in ["w1:t3", "w1:t1", "w1:t2"] {
        fake.clear_calls();
        assert_eq!(herdr.perform(Tab::Next, &generation, 0), Ok(()));
        assert_eq!(fake.focus().as_deref(), Some(expected));
        assert_eq!(fake.calls(), ["tab list", &format!("tab focus {expected}")]);
    }
    // Previous wraps from the first tab to the last tab.
    for expected in ["w1:t1", "w1:t3", "w1:t2"] {
        fake.clear_calls();
        assert_eq!(herdr.perform(Tab::Previous, &generation, 0), Ok(()));
        assert_eq!(fake.focus().as_deref(), Some(expected));
        assert_eq!(fake.calls(), ["tab list", &format!("tab focus {expected}")]);
    }
    // The other workspace was never touched.
    assert!(fake.calls().iter().all(|call| !call.contains("w2")));
    assert!(fake.state().contains("w2 w2:t1 1 0"));
    assert!(fake.state().contains("w2 w2:t2 2 0"));
}

#[test]
fn close_closes_only_the_focused_tab_without_confirmation() {
    let _guard = lock_tests();
    let (_temp, fake) = setup(
        "close",
        &[
            ("w1", "w1:t1", 1, false),
            ("w1", "w1:t2", 2, true),
            ("w1", "w1:t3", 3, false),
        ],
    );
    let herdr = Herdr::with_program(fake.bin.clone());
    let generation = Generation::default();
    assert_eq!(herdr.perform(Tab::Close, &generation, 0), Ok(()));
    assert_eq!(fake.calls(), ["tab list", "tab close w1:t2"]);
    assert!(!fake.state().contains("w1:t2"));
    assert!(fake.state().contains("w1:t1"));
    assert!(fake.state().contains("w1:t3"));
    assert_eq!(fake.focus().as_deref(), Some("w1:t1"));
}

#[test]
fn a_single_tab_workspace_stays_put_for_next_and_previous() {
    let _guard = lock_tests();
    let (_temp, fake) = setup(
        "single",
        &[("w1", "w1:t1", 1, true), ("w2", "w2:t1", 1, false)],
    );
    let herdr = Herdr::with_program(fake.bin.clone());
    let generation = Generation::default();
    for action in [Tab::Next, Tab::Previous] {
        fake.clear_calls();
        assert_eq!(herdr.perform(action, &generation, 0), Ok(()));
        // Only the listing ran: focusing the already focused tab is a no-op.
        assert_eq!(fake.calls(), ["tab list"]);
        assert_eq!(fake.focus().as_deref(), Some("w1:t1"));
    }
    fake.clear_calls();
    assert_eq!(herdr.perform(Tab::Close, &generation, 0), Ok(()));
    assert_eq!(fake.calls(), ["tab list", "tab close w1:t1"]);
    assert!(!fake.state().contains("w1:t1"));
    // The other workspace still exists.
    assert!(fake.state().contains("w2 w2:t1"));
}

#[test]
fn plan_rejects_ambiguous_or_malformed_lists() {
    let _guard = lock_tests();
    let err = |json: &str, action: Tab| plan(json, action);
    assert_eq!(
        err("not json", Tab::Next),
        Err(Failure::Protocol("invalid JSON"))
    );
    assert_eq!(
        err(r#"{"result":{"tabs":[]}}"#, Tab::Next),
        Err(Failure::Protocol("no focused tab"))
    );
    let two_focused = r#"{"result":{"tabs":[
        {"tab_id":"w1:t1","workspace_id":"w1","number":1,"focused":true},
        {"tab_id":"w1:t2","workspace_id":"w1","number":2,"focused":true}
    ]}}"#;
    assert_eq!(
        err(two_focused, Tab::Next),
        Err(Failure::Protocol("more than one focused tab"))
    );
    let duplicate_number = r#"{"result":{"tabs":[
        {"tab_id":"w1:t1","workspace_id":"w1","number":1,"focused":true},
        {"tab_id":"w1:t2","workspace_id":"w1","number":1,"focused":false}
    ]}}"#;
    assert_eq!(
        err(duplicate_number, Tab::Next),
        Err(Failure::Protocol("duplicate tab number"))
    );
    let duplicate_id = r#"{"result":{"tabs":[
        {"tab_id":"w1:t1","workspace_id":"w1","number":1,"focused":true},
        {"tab_id":"w1:t1","workspace_id":"w1","number":2,"focused":false}
    ]}}"#;
    assert_eq!(
        err(duplicate_id, Tab::Next),
        Err(Failure::Protocol("duplicate tab id"))
    );
    let empty_id = r#"{"result":{"tabs":[
        {"tab_id":"w1:t1","workspace_id":"w1","number":1,"focused":true},
        {"tab_id":"","workspace_id":"w1","number":2,"focused":false}
    ]}}"#;
    assert_eq!(
        err(empty_id, Tab::Next),
        Err(Failure::Protocol("a tab has no id"))
    );
    let empty_focused = r#"{"result":{"tabs":[
        {"tab_id":"","workspace_id":"w1","number":1,"focused":true}
    ]}}"#;
    assert_eq!(
        err(empty_focused, Tab::Close),
        Err(Failure::Protocol("the focused tab has no id or workspace"))
    );
    let missing_field = r#"{"result":{"tabs":[{"tab_id":"w1:t1"}]}}"#;
    assert_eq!(
        err(missing_field, Tab::Next),
        Err(Failure::Protocol("invalid JSON"))
    );
}

#[test]
fn failed_herdr_commands_do_nothing_and_report_an_error() {
    let _guard = lock_tests();
    let (_temp, fake) = setup(
        "fails",
        &[("w1", "w1:t1", 1, false), ("w1", "w1:t2", 2, true)],
    );
    let herdr = Herdr::with_program(fake.bin.clone());
    let generation = Generation::default();

    // Listing fails.
    fake.set_fail(Some("tab list"));
    assert_eq!(
        herdr.perform(Tab::Next, &generation, 0),
        Err(Failure::Failed(Some(3)))
    );
    assert_eq!(fake.calls(), ["tab list"]);
    assert_eq!(fake.focus().as_deref(), Some("w1:t2"));

    // Focusing fails; nothing was moved.
    fake.clear_calls();
    fake.set_fail(Some("tab focus"));
    assert_eq!(
        herdr.perform(Tab::Next, &generation, 0),
        Err(Failure::Failed(Some(3)))
    );
    assert_eq!(fake.calls(), ["tab list", "tab focus w1:t1"]);
    assert_eq!(fake.focus().as_deref(), Some("w1:t2"));

    // Closing fails; the tab stays.
    fake.clear_calls();
    fake.set_fail(Some("tab close"));
    assert_eq!(
        herdr.perform(Tab::Close, &generation, 0),
        Err(Failure::Failed(Some(3)))
    );
    assert_eq!(fake.calls(), ["tab list", "tab close w1:t2"]);
    assert!(fake.state().contains("w1:t2"));

    // A malformed list from herdr is an error, not a guess.
    fake.clear_calls();
    fake.set_fail(None);
    fs::write(fake.dir.join("state"), "").unwrap();
    assert_eq!(
        herdr.perform(Tab::Next, &generation, 0),
        Err(Failure::Protocol("no focused tab"))
    );
    assert_eq!(fake.calls(), ["tab list"]);
}

#[test]
fn a_missing_herdr_is_unavailable() {
    let _guard = lock_tests();
    let herdr = Herdr::with_program("/nonexistent/dilo-herdr");
    let generation = Generation::default();
    assert_eq!(
        herdr.perform(Tab::Next, &generation, 0),
        Err(Failure::Unavailable)
    );
}

#[test]
fn a_hung_herdr_is_killed_after_the_timeout() {
    let _guard = lock_tests();
    let (_temp, fake) = setup("hang", &[("w1", "w1:t1", 1, true)]);
    fake.set_hang(true);
    let herdr = Herdr::with_program(fake.bin.clone()).with_timeout(Duration::from_millis(220));
    let generation = Generation::default();
    let started = Instant::now();
    assert_eq!(
        herdr.perform(Tab::Close, &generation, 0),
        Err(Failure::Timeout)
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(200),
        "timeout fired too early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout took too long: {elapsed:?}"
    );
    assert_eq!(fake.calls(), ["tab list"]);
    assert!(fake.state().contains("w1:t1"), "tab must not be closed");
    let sleepers = fake.sleeper_pids();
    assert!(!sleepers.is_empty(), "fake herdr did not record its sleep");
    for pid in sleepers {
        wait_dead(pid);
    }
}

#[test]
fn cancellation_kills_a_hung_herdr_before_the_action() {
    let _guard = lock_tests();
    let (_temp, fake) = setup("cancel", &[("w1", "w1:t1", 1, true)]);
    fake.set_hang(true);
    let herdr = Herdr::with_program(fake.bin.clone()).with_timeout(Duration::from_secs(10));
    let generation = Generation::default();
    let gen_clone = generation.clone();
    let handle = thread::spawn(move || herdr.perform(Tab::Close, &gen_clone, 0));

    let deadline = Instant::now() + Duration::from_secs(3);
    while fake.calls().is_empty() {
        assert!(Instant::now() < deadline, "fake herdr was never started");
        thread::sleep(Duration::from_millis(10));
    }
    let cancelled_at = Instant::now();
    generation.cancel();
    assert_eq!(handle.join().unwrap(), Err(Failure::Cancelled));
    let delay = cancelled_at.elapsed();
    assert!(
        delay < Duration::from_millis(500),
        "cancellation took {delay:?}"
    );
    assert!(fake.state().contains("w1:t1"), "tab must not be closed");
    for pid in fake.sleeper_pids() {
        wait_dead(pid);
    }

    // A stale generation never starts herdr at all.
    fake.clear_calls();
    assert_eq!(
        Herdr::with_program(fake.bin.clone()).perform(Tab::Next, &generation, 0),
        Err(Failure::Cancelled)
    );
    assert!(fake.calls().is_empty());
}

fn wait_detect(root: u32, expected: Presence) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if detect(root) == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "detect({root}) stayed {:?}, expected {expected:?}",
            detect(root)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn write_executable(path: &Path, text: &str) {
    fs::write(path, text).expect("write test script");
    let mut perms = fs::metadata(path).expect("script metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod test script");
}

/// Builds a fake Ptyxis process tree: one `ptyxis` window process with one shared
/// `ptyxis-agent`, which owns the terminal children. Returns the `ptyxis` path.
fn fake_ptyxis_tree(
    dir: &Path,
    fake: &FakeHerdr,
    herdr_terminal: bool,
    plain_terminal: bool,
) -> PathBuf {
    fs::create_dir_all(dir).expect("create ptyxis tree dir");
    let agent = dir.join("ptyxis-agent");
    let mut body = String::from("#!/bin/sh\n");
    if herdr_terminal {
        body.push_str(&format!("'{}' &\n", fake.bin.display()));
    }
    if plain_terminal {
        body.push_str("'/bin/sleep' 30 &\n");
    }
    body.push_str("wait\n");
    write_executable(&agent, &body);
    let ptyxis = dir.join("ptyxis");
    write_executable(
        &ptyxis,
        &format!("#!/bin/sh\n'{}' &\nwait\n", agent.display()),
    );
    ptyxis
}

#[test]
fn detection_refuses_shared_ptyxis_processes() {
    let _guard = lock_tests();
    let (temp, fake) = setup("ptyxis", &[("w1", "w1:t1", 1, true)]);

    // One ptyxis process and one shared ptyxis-agent with two terminal children:
    // herdr runs in one and the active window is the plain shell. A single herdr TUI
    // in this tree must not be tied to the active window, or closing its tab would
    // act on the other window.
    let shared = fake_ptyxis_tree(&temp.0.join("service-two-terminals"), &fake, true, true);
    let service = GroupProc::spawn_script(&format!(
        "exec '{}' --gapplication-service",
        shared.display()
    ));
    wait_detect(service.pid(), Presence::Uncertain);

    // Even a lone herdr child under a ptyxis process is not proof of one window:
    // Ptyxis shares the process and its ptyxis-agent across every window and tab.
    let single = fake_ptyxis_tree(&temp.0.join("service-one-terminal"), &fake, true, false);
    let single_proc = GroupProc::spawn_script(&format!(
        "exec '{}' --gapplication-service",
        single.display()
    ));
    wait_detect(single_proc.pid(), Presence::Uncertain);

    // A regular ptyxis process (no service flag) has the same shared tree shape.
    let regular = fake_ptyxis_tree(&temp.0.join("regular-two-terminals"), &fake, true, true);
    let regular_proc = GroupProc::spawn_script(&format!("exec '{}'", regular.display()));
    wait_detect(regular_proc.pid(), Presence::Uncertain);

    // A ptyxis tree with no herdr is still simply absent, so keys remain usable.
    let plain = fake_ptyxis_tree(&temp.0.join("plain"), &fake, false, true);
    let plain_proc = GroupProc::spawn_script(&format!(
        "exec '{}' --gapplication-service",
        plain.display()
    ));
    wait_detect(plain_proc.pid(), Presence::Absent);
}

#[test]
fn detection_requires_exactly_one_herdr_tui_under_the_window_process() {
    let _guard = lock_tests();
    let (_temp, fake) = setup("detect", &[("w1", "w1:t1", 1, true)]);
    let bin = fake.bin.display().to_string();
    let quoted = format!("'{}'", bin.replace('\'', "'\\''"));

    // Plain terminal: only a shell with a sleep child.
    let plain = GroupProc::spawn_script("sleep 30 & wait");
    plain.wait_children(1);
    wait_detect(plain.pid(), Presence::Absent);

    // One herdr TUI process under the terminal process.
    let active = GroupProc::spawn_script(&format!("{quoted} & wait"));
    active.wait_children(1);
    wait_detect(active.pid(), Presence::Active);

    // Two herdr TUI processes in the same tree are ambiguous.
    let twice = GroupProc::spawn_script(&format!("{quoted} & {quoted} & wait"));
    twice.wait_children(2);
    wait_detect(twice.pid(), Presence::Uncertain);

    // A one-shot `herdr tab list` child is not a herdr TUI showing in the terminal.
    fake.set_hang(true);
    let cli = GroupProc::spawn_script(&format!("{quoted} tab list & wait"));
    cli.wait_children(1);
    wait_detect(cli.pid(), Presence::Absent);
    fake.set_hang(false);

    // Unknown or vanished window processes cannot be tied to a herdr client.
    assert_eq!(detect(0), Presence::Uncertain);
    assert_eq!(detect(u32::MAX - 7), Presence::Uncertain);
}
