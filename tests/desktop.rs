//! Tests for the user-level commands: `install`, `install-autostart` and
//! `remove-autostart`. They use temporary directories and never touch the user's
//! account.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

fn temp_dir(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "dilo-cli-{name}-{}-{}-{}",
        std::process::id(),
        nanos,
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn autostart_commands_write_and_remove_an_entry_for_xfce_and_gnome() {
    let temp = temp_dir("autostart");
    let dir = temp.join("autostart");
    let exe = env!("CARGO_BIN_EXE_dilo");
    let output = Command::new(exe)
        .args(["install-autostart", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "install-autostart failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = dir.join("dilo.desktop");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        path.display().to_string()
    );
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("OnlyShowIn=XFCE;GNOME;\n"), "{text}");
    assert!(
        text.contains(&format!("Exec={exe} run\n")),
        "Exec should point to the running binary: {text}"
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o644
    );

    let output = Command::new(exe)
        .args(["remove-autostart", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!path.exists());
    // Removing again is a harmless success.
    let output = Command::new(exe)
        .args(["remove-autostart", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("no autostart entry"));
    let _ = fs::remove_dir_all(&temp);
}

#[test]
fn install_copies_the_binary_and_libvosk_into_the_given_home() {
    let temp = temp_dir("install");
    let home = temp.join("home");
    fs::create_dir_all(&home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_dilo"))
        .arg("install")
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    let binary = home.join(".local/bin/dilo");
    let library = home.join(".local/lib/dilo/libvosk.so");
    assert_eq!(lines[0], binary.display().to_string());
    assert_eq!(lines[1], library.display().to_string());
    assert!(binary.is_file());
    assert!(library.is_file());
    assert_eq!(
        fs::metadata(&binary).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(&library).unwrap().permissions().mode() & 0o777,
        0o755
    );
    // The installed binary itself runs (its dynamic loader finds libvosk via its
    // runtime path) and reports usage for bad arguments.
    let output = Command::new(&binary).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage: dilo"));
    let _ = fs::remove_dir_all(&temp);
}

#[test]
fn bad_usage_is_rejected() {
    let exe = env!("CARGO_BIN_EXE_dilo");
    for args in [
        vec!["install-autostart", "--bogus"],
        vec!["remove-autostart", "--dir"],
        vec!["install", "extra"],
        vec!["install-gnome-extension", "--dir"],
    ] {
        let output = Command::new(exe).args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}
