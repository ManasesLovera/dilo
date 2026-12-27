//! Installing the binary and the GNOME extension for the user, and managing the
//! autostart entry.
//!
//! `dilo install` copies the running binary to `~/.local/bin/dilo` and `libvosk.so`
//! to `~/.local/lib/dilo/`. The binary's runtime path includes
//! `$ORIGIN/../lib/dilo`, so the installed copy finds libvosk there even if the
//! directory it was built against moves. The Vosk models stay in
//! `~/.local/share/dilo/`.
//!
//! `dilo install-autostart` writes an XDG autostart entry with
//! `OnlyShowIn=XFCE;GNOME;` so Dilo starts only in Xfce and GNOME. The running app
//! waits for microphone capture and for the status area (StatusNotifierWatcher and
//! host) when they are not ready yet. `dilo remove-autostart` deletes the entry.
//!
//! `dilo install-gnome-extension` writes the GNOME Shell extension, which is embedded
//! in the binary, or copies the one given with `--from`. It never enables it or
//! changes a setting.

use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt as _, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::gnome::EXTENSION_UUID;

/// Environment variable used by `build.rs` to record the directory that holds
/// `libvosk.so`; the installed binary searches it through its runtime path.
pub const LIBVOSK_FILE: &str = "libvosk.so";

/// Filename of the XDG autostart entry.
pub const AUTOSTART_FILE: &str = "dilo.desktop";

macro_rules! extension_file {
    ($name:literal) => {
        (
            $name,
            include_bytes!(concat!("../gnome-extension/", $name)).as_slice(),
        )
    };
}

/// The files of `gnome-extension/`, so that an installed Dilo needs no sources.
const EXTENSION_FILES: &[(&str, &[u8])] = &[
    extension_file!("README.md"),
    extension_file!("auth.js"),
    extension_file!("call.js"),
    extension_file!("extension.js"),
    extension_file!("hotkey.js"),
    extension_file!("input.js"),
    extension_file!("keymaps.js"),
    extension_file!("logo.svg"),
    extension_file!("metadata.json"),
    extension_file!("overlay.js"),
    extension_file!("protocol.js"),
    extension_file!("schemas/org.gnome.shell.extensions.dilo.gschema.xml"),
    extension_file!("service.js"),
    extension_file!("stylesheet.css"),
    extension_file!("windows.js"),
];

/// Exit status for wrong usage.
const BAD_INPUT: u8 = 2;

static TEMP: AtomicU64 = AtomicU64::new(0);

fn home_dir() -> Result<PathBuf, String> {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_owned())
}

/// `$XDG_CONFIG_HOME/autostart`, falling back to `~/.config/autostart`.
pub fn default_autostart_dir() -> Result<PathBuf, String> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home_dir().ok().map(|home| home.join(".config")))
        .ok_or_else(|| "HOME is not set".to_owned())?;
    Ok(base.join("autostart"))
}

/// `$XDG_DATA_HOME/gnome-shell/extensions`, falling back to `~/.local/share`.
pub fn default_extensions_dir() -> Result<PathBuf, String> {
    let base = match env::var_os("XDG_DATA_HOME").map(PathBuf::from) {
        Some(path) if path.is_absolute() => path,
        _ => home_dir()?.join(".local/share"),
    };
    Ok(base.join("gnome-shell/extensions"))
}

/// Quotes one argument for the desktop entry `Exec` key.
fn desktop_exec_quote(arg: &str) -> String {
    let simple = !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./+:,@%".contains(&byte));
    if simple {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for ch in arg.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// Contents of the autostart entry for `exe`.
pub fn autostart_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Dilo\n\
         Comment=Voice remote control for the Linux desktop\n\
         Exec={} run\n\
         OnlyShowIn=XFCE;GNOME;\n\
         Terminal=false\n\
         NoDisplay=true\n\
         StartupNotify=false\n\
         Hidden=false\n",
        desktop_exec_quote(&exe.to_string_lossy())
    )
}

/// Writes the autostart entry for `exe` into `dir`. Returns the file path.
pub fn install_autostart(dir: &Path, exe: &Path) -> io::Result<PathBuf> {
    let exe = std::path::absolute(exe)?;
    fs::create_dir_all(dir)?;
    let path = dir.join(AUTOSTART_FILE);
    let text = autostart_entry(&exe);
    write_atomic(&path, text.as_bytes(), 0o644)?;
    Ok(path)
}

/// Removes the autostart entry from `dir`. Returns whether a file was removed.
pub fn remove_autostart(dir: &Path) -> io::Result<bool> {
    let path = dir.join(AUTOSTART_FILE);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Paths written by [`install_binary`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub binary: PathBuf,
    pub library: PathBuf,
}

/// Copies `exe` to `~/.local/bin/dilo` and `libvosk` to `~/.local/lib/dilo/`.
pub fn install_binary(home: &Path, exe: &Path, libvosk: &Path) -> io::Result<Installed> {
    if !libvosk.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} does not exist", libvosk.display()),
        ));
    }
    let bin_dir = home.join(".local/bin");
    let lib_dir = home.join(".local/lib/dilo");
    fs::create_dir_all(&bin_dir)?;
    fs::create_dir_all(&lib_dir)?;
    let binary = bin_dir.join("dilo");
    let library = lib_dir.join(LIBVOSK_FILE);
    copy_if_different(exe, &binary, 0o755)?;
    copy_if_different(libvosk, &library, 0o755)?;
    Ok(Installed { binary, library })
}

fn copy_if_different(source: &Path, destination: &Path, mode: u32) -> io::Result<()> {
    if source == destination {
        fs::set_permissions(destination, fs::Permissions::from_mode(mode))?;
        return Ok(());
    }
    if let (Ok(from), Ok(to)) = (source.canonicalize(), destination.canonicalize())
        && from == to
    {
        return Ok(());
    }
    let tmp = temp_path(destination);
    let result = (|| {
        let mut input = fs::File::open(source)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)?;
        io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        fs::rename(&tmp, destination)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn temp_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("dilo"),
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ))
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let tmp = temp_path(path);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)?;

        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Checks that `source` holds the Dilo extension and not something else.
fn check_extension_source(source: &Path) -> io::Result<()> {
    let metadata = source.join("metadata.json");
    let problem = |kind: io::ErrorKind, text: String| {
        io::Error::new(kind, format!("{}: {text}", metadata.display()))
    };
    let text =
        fs::read_to_string(&metadata).map_err(|error| problem(error.kind(), error.to_string()))?;
    let json: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| problem(io::ErrorKind::InvalidData, error.to_string()))?;
    if json["uuid"].as_str() != Some(EXTENSION_UUID) {
        return Err(problem(
            io::ErrorKind::InvalidData,
            format!("the uuid is not {EXTENSION_UUID}"),
        ));
    }
    Ok(())
}

/// Installs the extension in `source` as `dir/<uuid>`, replacing an older copy only
/// once the new one is complete. Returns the installed directory.
pub fn install_extension(dir: &Path, source: &Path) -> io::Result<PathBuf> {
    check_extension_source(source)?;
    let target = dir.join(EXTENSION_UUID);
    if let (Ok(from), Ok(to)) = (source.canonicalize(), target.canonicalize())
        && from == to
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the source is the installed extension itself",
        ));
    }
    place_extension(dir, |new| copy_extension(source, new))
}

/// Like [`install_extension`], with the files that are embedded in this binary.
pub fn install_embedded_extension(dir: &Path) -> io::Result<PathBuf> {
    place_extension(dir, write_embedded)
}

fn write_embedded(destination: &Path) -> io::Result<()> {
    for (name, bytes) in EXTENSION_FILES {
        let to = destination.join(name);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        write_atomic(&to, bytes, 0o644)?;
    }
    Ok(())
}

/// Lets `fill` write a new copy beside the old one, then swaps them.
fn place_extension(dir: &Path, fill: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let target = dir.join(EXTENSION_UUID);
    let new = temp_path(&target);
    let result = fill(&new)
        .and_then(|()| compile_schemas(&new.join("schemas")))
        .and_then(|()| replace_dir(&new, &target));
    if result.is_err() {
        let _ = fs::remove_dir_all(&new);
    }
    result.map(|()| target)
}

/// Copies the regular files, without hidden ones and the compiled schema.
fn copy_extension(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') || name == "gschemas.compiled" {
            continue;
        }
        let to = destination.join(&name);
        // Does not follow symbolic links, so those are left out too.
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_extension(&entry.path(), &to)?;
        } else if kind.is_file() {
            write_atomic(&to, &fs::read(entry.path())?, 0o644)?;
        }
    }
    Ok(())
}

/// Compiles the settings schema, if there is one. GNOME Shell cannot load the
/// extension's settings without the compiled file.
fn compile_schemas(schemas: &Path) -> io::Result<()> {
    const TOOL: &str = "glib-compile-schemas";
    if !schemas.is_dir() {
        return Ok(());
    }
    let output = Command::new(TOOL)
        .arg("--strict")
        .arg(schemas)
        .output()
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot run {TOOL} (package libglib2.0-bin on Ubuntu): {error}"),
            )
        })?;
    if output.status.success() {
        return Ok(());
    }
    let problem = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(format!("{TOOL}: {}", problem.trim())))
}

/// Moves `new` to `target`, and puts an older `target` back if that fails.
fn replace_dir(new: &Path, target: &Path) -> io::Result<()> {
    let old = temp_path(target);
    let had_old = match fs::rename(target, &old) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if let Err(error) = fs::rename(new, target) {
        if had_old {
            let _ = fs::rename(&old, target);
        }
        return Err(error);
    }
    if had_old {
        // The new copy is in place, so a leftover is not a failure. If `old` is a
        // symbolic link, only the link is removed.
        let _ = fs::remove_dir_all(&old);
    }
    Ok(())
}

fn parse_dir(args: &[String], usage: &str) -> Result<Option<PathBuf>, ExitCode> {
    let mut dir = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--dir", Some(value)) => dir = Some(PathBuf::from(value)),
            _ => {
                eprintln!("{usage}");
                return Err(ExitCode::from(BAD_INPUT));
            }
        }
    }
    Ok(dir)
}

/// `dilo install-autostart [--dir <directory>]`.
pub fn install_autostart_command(args: &[String]) -> ExitCode {
    const USAGE: &str = "usage: dilo install-autostart [--dir <directory>]";
    let dir = match parse_dir(args, USAGE) {
        Ok(dir) => dir,
        Err(code) => return code,
    };
    let dir = match dir.map(Ok).unwrap_or_else(default_autostart_dir) {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("dilo: cannot find the autostart directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Ok(exe) = env::current_exe() else {
        eprintln!("dilo: cannot find my own path");
        return ExitCode::FAILURE;
    };
    match install_autostart(&dir, &exe) {
        Ok(path) => {
            println!("{}", path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("dilo: cannot install the autostart entry: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `dilo remove-autostart [--dir <directory>]`.
pub fn remove_autostart_command(args: &[String]) -> ExitCode {
    const USAGE: &str = "usage: dilo remove-autostart [--dir <directory>]";
    let dir = match parse_dir(args, USAGE) {
        Ok(dir) => dir,
        Err(code) => return code,
    };
    let dir = match dir.map(Ok).unwrap_or_else(default_autostart_dir) {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("dilo: cannot find the autostart directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    match remove_autostart(&dir) {
        Ok(true) => {
            println!("removed {}", dir.join(AUTOSTART_FILE).display());
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!(
                "no autostart entry at {}",
                dir.join(AUTOSTART_FILE).display()
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("dilo: cannot remove the autostart entry: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `dilo install-gnome-extension [--dir <directory>] [--from <directory>]`.
pub fn install_gnome_extension_command(args: &[String]) -> ExitCode {
    let mut dir = None;
    let mut source = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match (arg.as_str(), rest.next()) {
            ("--dir", Some(value)) => dir = Some(PathBuf::from(value)),
            ("--from", Some(value)) => source = Some(PathBuf::from(value)),
            _ => {
                eprintln!(
                    "usage: dilo install-gnome-extension [--dir <directory>] [--from <directory>]"
                );
                return ExitCode::from(BAD_INPUT);
            }
        }
    }
    let dir = match dir.map(Ok).unwrap_or_else(default_extensions_dir) {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("dilo: cannot find the extensions directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    let installed = match source {
        Some(source) => install_extension(&dir, &source),
        None => install_embedded_extension(&dir),
    };
    match installed {
        Ok(path) => {
            println!("{}", path.display());
            println!("Next steps:");
            println!(
                "  1. Save your work, then log out and back in, so GNOME finds the extension."
            );
            println!("  2. Run: gnome-extensions enable {EXTENSION_UUID}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("dilo: cannot install the GNOME extension: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `dilo install`: copies this binary and libvosk for the current user.
pub fn install_command(args: &[String]) -> ExitCode {
    const USAGE: &str = "usage: dilo install";
    if !args.is_empty() {
        eprintln!("{USAGE}");
        return ExitCode::from(BAD_INPUT);
    }
    let home = match home_dir() {
        Ok(home) => home,
        Err(error) => {
            eprintln!("dilo: cannot find the home directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Ok(exe) = env::current_exe() else {
        eprintln!("dilo: cannot find my own path");
        return ExitCode::FAILURE;
    };
    let lib_dir = PathBuf::from(env!("DILO_VOSK_LIB_DIR"));
    let libvosk = if lib_dir.is_dir() {
        lib_dir.join(LIBVOSK_FILE)
    } else {
        lib_dir
    };
    match install_binary(&home, &exe, &libvosk) {
        Ok(installed) => {
            println!("{}", installed.binary.display());
            println!("{}", installed.library.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "dilo: cannot install: {error} (build with VOSK_LIB_DIR pointing to libvosk.so)"
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let dir = env::temp_dir().join(format!(
                "dilo-desktop-{name}-{}-{}",
                std::process::id(),
                TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn autostart_entry_is_for_xfce_and_gnome_and_quotes_the_path() {
        let entry = autostart_entry(Path::new("/home/a b/.local/bin/dilo"));
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("Type=Application\n"));
        assert!(entry.contains("Name=Dilo\n"));
        assert!(entry.contains("Exec=\"/home/a b/.local/bin/dilo\" run\n"));
        let dollar = autostart_entry(Path::new("/tmp/$HOME`x\"/dilo"));
        assert!(dollar.contains("Exec=\"/tmp/\\$HOME\\`x\\\"/dilo\" run\n"));
        assert!(entry.contains("OnlyShowIn=XFCE;GNOME;\n"));
        assert!(!entry.contains("NotShowIn="));
        assert!(entry.contains("Hidden=false\n"));
        let plain = autostart_entry(Path::new("/usr/bin/dilo"));
        assert!(plain.contains("Exec=/usr/bin/dilo run\n"));
    }

    #[test]
    fn install_and_remove_the_autostart_entry() {
        let temp = Temp::new("autostart");
        let dir = temp.0.join("autostart");
        let exe = temp.0.join("bin").join("dilo");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"binary").unwrap();
        let path = install_autostart(&dir, &exe).unwrap();
        assert_eq!(path, dir.join("dilo.desktop"));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(&format!("Exec={} run\n", exe.display())));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        // Installing again replaces the entry.
        fs::write(&path, b"old").unwrap();
        install_autostart(&dir, &exe).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert!(remove_autostart(&dir).unwrap());
        assert!(!path.exists());
        assert!(!remove_autostart(&dir).unwrap());
    }

    #[test]
    fn install_binary_copies_the_binary_and_libvosk() {
        let temp = Temp::new("install");
        let home = temp.0.join("home");
        let exe = temp.0.join("target/release/dilo");
        let lib = temp
            .0
            .join("vosk-linux-x86_64-0.3.45/vosk-linux-x86_64-0.3.45/libvosk.so");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(lib.parent().unwrap()).unwrap();
        fs::write(&exe, b"dilo binary").unwrap();
        fs::write(&lib, b"vosk library").unwrap();
        let installed = install_binary(&home, &exe, &lib).unwrap();
        assert_eq!(installed.binary, home.join(".local/bin/dilo"));
        assert_eq!(installed.library, home.join(".local/lib/dilo/libvosk.so"));
        assert_eq!(fs::read(&installed.binary).unwrap(), b"dilo binary");
        assert_eq!(fs::read(&installed.library).unwrap(), b"vosk library");
        for path in [&installed.binary, &installed.library] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        // Installing again works, including when the source is already the target.
        install_binary(&home, &exe, &lib).unwrap();
        let again = install_binary(&home, &installed.binary, &installed.library).unwrap();
        assert_eq!(again, installed);
        // A missing library is reported clearly and leaves the binary untouched.
        let missing = temp.0.join("missing.so");
        let error = install_binary(&home, &exe, &missing).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("missing.so"));
        // Temp files are not left behind.
        let leftovers: Vec<_> = fs::read_dir(home.join(".local/bin"))
            .unwrap()
            .chain(fs::read_dir(home.join(".local/lib/dilo")).unwrap())
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// An extension without a schema, so that no other program runs.
    fn fake_extension(root: &Path) -> PathBuf {
        let source = root.join("gnome-extension");
        fs::create_dir_all(source.join("ui")).unwrap();
        let metadata = format!(r#"{{"uuid": "{EXTENSION_UUID}"}}"#);
        fs::write(source.join("metadata.json"), metadata).unwrap();
        fs::write(source.join("extension.js"), "new").unwrap();
        fs::write(source.join("ui/box.js"), "box").unwrap();
        fs::write(source.join(".hidden"), "").unwrap();
        source
    }

    #[test]
    fn install_extension_replaces_the_old_copy() {
        let temp = Temp::new("extension");
        let source = fake_extension(&temp.0);
        let dir = temp.0.join("extensions");
        let old = dir.join(EXTENSION_UUID);
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("removed.js"), "old").unwrap();

        let installed = install_extension(&dir, &source).unwrap();
        assert_eq!(installed, old);
        let read = |name: &str| fs::read_to_string(installed.join(name)).unwrap();
        assert_eq!(read("extension.js"), "new");
        assert_eq!(read("ui/box.js"), "box");
        assert!(!installed.join("removed.js").exists());
        assert!(!installed.join(".hidden").exists());
        // Nothing temporary is left, and the source cannot be the target.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert!(install_extension(&dir, &installed).is_err());
    }

    #[test]
    fn install_extension_refuses_other_extensions() {
        let temp = Temp::new("other-extension");
        let source = fake_extension(&temp.0);
        fs::write(
            source.join("metadata.json"),
            r#"{"uuid": "other@example.com"}"#,
        )
        .unwrap();
        let dir = temp.0.join("extensions");
        let error = install_extension(&dir, &source).unwrap_err();
        assert!(error.to_string().contains(EXTENSION_UUID));
        assert!(!dir.exists());
        assert!(install_extension(&dir, &temp.0.join("missing")).is_err());
    }

    #[test]
    fn every_extension_file_is_embedded() {
        fn walk(dir: &Path, root: &Path, names: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, root, names);
                } else if path.file_name().unwrap() != "gschemas.compiled" {
                    let name = path.strip_prefix(root).unwrap();
                    names.push(name.to_str().unwrap().to_owned());
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("gnome-extension");
        let mut sources = Vec::new();
        walk(&root, &root, &mut sources);
        sources.sort();
        let embedded: Vec<&str> = EXTENSION_FILES.iter().map(|(name, _)| *name).collect();
        assert_eq!(sources, embedded);

        let temp = Temp::new("embedded");
        write_embedded(&temp.0).unwrap();
        check_extension_source(&temp.0).unwrap();
    }
}
