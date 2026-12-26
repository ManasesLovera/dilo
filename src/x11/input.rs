//! XTEST pointer and keyboard input, including temporary Unicode key mappings.
//!
//! Temporary Unicode keycodes are restored when [`Input`] is dropped and when the
//! process receives `SIGTERM` or `SIGINT`. `SIGKILL` cannot be caught, so a process
//! killed with `SIGKILL` leaves its temporary keycodes in place until the X server
//! resets or the keyboard layout is reloaded.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use signal_hook::{
    consts::signal::{SIGINT, SIGTERM},
    iterator::Signals,
};
use x11rb::{
    connection::Connection as _,
    protocol::{xproto::*, xtest::ConnectionExt as _},
    rust_connection::RustConnection,
};
use xkeysym::Keysym;

use super::{Result, X11, X11Error, active_window};
use crate::{
    command::{Key, Scroll},
    core::Generation,
};

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION_NOTIFY: u8 = 6;

const KEYSYM_SHIFT_L: u32 = 0xffe1;
const KEYSYM_SHIFT_R: u32 = 0xffe2;

const TYPE_BATCH_SIZE: usize = 4;
const TYPE_BATCH_DELAY: Duration = Duration::from_millis(1);
// Give target clients a moment to consume the final XTEST key events before restoring
// temporary keysyms; XTEST request completion only means the server queued them.
const RESTORE_SETTLE_DELAY: Duration = Duration::from_millis(40);

#[derive(Clone)]
struct MappingRestore {
    owner: u64,
    display: Option<String>,
    code: Keycode,
    per_code: u8,
    original: Vec<u32>,
}

static NEXT_MAP_ID: AtomicU64 = AtomicU64::new(1);
static MAPPING_RESTORES: OnceLock<Mutex<Vec<MappingRestore>>> = OnceLock::new();
static SIGNAL_HANDLER: OnceLock<()> = OnceLock::new();
static DEFER_SIGNAL_EXIT: AtomicBool = AtomicBool::new(false);

/// Lets the runtime handle SIGINT and SIGTERM and exit cleanly. The signal handler
/// installed with the temporary Unicode map then only restores the keyboard map;
/// dropping [`Input`] restores it again when the runtime shuts down.
pub fn defer_signal_exit() {
    DEFER_SIGNAL_EXIT.store(true, Ordering::SeqCst);
}

fn mapping_restores() -> &'static Mutex<Vec<MappingRestore>> {
    MAPPING_RESTORES.get_or_init(|| Mutex::new(Vec::new()))
}

fn lock_mapping_restores() -> MutexGuard<'static, Vec<MappingRestore>> {
    mapping_restores()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn register_mapping(entry: MappingRestore) {
    lock_mapping_restores().push(entry);
}

fn remove_mapping(owner: u64, code: Keycode) {
    lock_mapping_restores().retain(|entry| entry.owner != owner || entry.code != code);
}

fn remove_owner(owner: u64) {
    lock_mapping_restores().retain(|entry| entry.owner != owner);
}

fn restore_entries(entries: Vec<MappingRestore>) {
    let mut by_display: HashMap<Option<String>, Vec<MappingRestore>> = HashMap::new();
    for entry in entries {
        by_display
            .entry(entry.display.clone())
            .or_default()
            .push(entry);
    }
    for (display, entries) in by_display {
        let Ok((conn, _)) = RustConnection::connect(display.as_deref()) else {
            continue;
        };
        for entry in entries {
            if let Ok(cookie) =
                conn.change_keyboard_mapping(1, entry.code, entry.per_code, &entry.original)
            {
                let _ = cookie.check();
            }
        }
        let _ = conn.flush();
        // Round-trip so the server has applied the restored mapping before we return.
        if let Ok(cookie) = conn.get_input_focus() {
            let _ = cookie.reply();
        }
    }
}

fn restore_all_mappings() {
    let entries = {
        let mut guard = lock_mapping_restores();
        if guard.is_empty() {
            return;
        }
        std::mem::take(&mut *guard)
    };
    thread::sleep(RESTORE_SETTLE_DELAY);
    restore_entries(entries);
}

fn install_signal_handler() {
    let _ = SIGNAL_HANDLER.get_or_init(|| {
        let Ok(mut signals) = Signals::new([SIGTERM, SIGINT]) else {
            return;
        };
        let _ = thread::Builder::new()
            .name("dilo-x11-signal".into())
            .spawn(move || {
                for signal in signals.forever() {
                    restore_all_mappings();
                    if DEFER_SIGNAL_EXIT.load(Ordering::SeqCst) {
                        continue;
                    }
                    let _ = signal_hook::low_level::emulate_default_handler(signal);
                    std::process::exit(128 + signal);
                }
            });
    });
}

/// Sends pointer, scroll, key, chord, and Unicode typing events through XTEST.
///
/// Any spare keycodes temporarily remapped for Unicode characters are restored when
/// this value is dropped, or on `SIGTERM`/`SIGINT`.
pub struct Input<'a> {
    x11: &'a X11,
    unicode: RefCell<Option<UnicodeMap<'a>>>,
}

impl<'a> Input<'a> {
    pub fn new(x11: &'a X11) -> Self {
        Self {
            x11,
            unicode: RefCell::new(None),
        }
    }

    /// Invalidates the cached keyboard mapping after a layout change (`MappingNotify`).
    pub fn refresh_keymap(&self) {
        self.unicode.borrow_mut().take();
    }

    pub fn move_pointer(&self, x: i32, y: i32) -> Result<()> {
        let rx = x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let ry = y.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        self.x11
            .conn
            .xtest_fake_input(MOTION_NOTIFY, 0, 0, self.x11.root, rx, ry, 0)?
            .check()?;
        self.x11.conn.flush()?;
        Ok(())
    }

    pub fn click(&self, x: i32, y: i32, button: u8) -> Result<()> {
        self.move_pointer(x, y)?;
        self.fake(BUTTON_PRESS, button)?;
        self.fake(BUTTON_RELEASE, button)?;
        self.x11.conn.flush()?;
        Ok(())
    }

    /// Current pointer position in root coordinates.
    pub fn pointer_position(&self) -> Result<(i32, i32)> {
        let reply = self.x11.conn.query_pointer(self.x11.root)?.reply()?;
        Ok((i32::from(reply.root_x), i32::from(reply.root_y)))
    }

    pub fn scroll(&self, direction: Scroll) -> Result<()> {
        let button = if direction == Scroll::Up { 4 } else { 5 };
        for _ in 0..3 {
            self.fake(BUTTON_PRESS, button)?;
            self.fake(BUTTON_RELEASE, button)?;
        }
        self.x11.conn.flush()?;
        Ok(())
    }

    pub fn key(&self, name: &str) -> Result<()> {
        let sym = named_keysym(name)
            .ok_or_else(|| X11Error::Unsupported(format!("unknown key: {name}")))?;
        let map = Keymap::load(self.x11)?;
        let (code, shift) = map
            .find(sym)
            .ok_or_else(|| X11Error::Unsupported(format!("keysym {sym:#x} not on keyboard")))?;
        self.tap_code(&map, code, shift)?;
        self.x11.conn.flush()?;
        Ok(())
    }

    pub fn chord(&self, names: &[&str]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let map = Keymap::load(self.x11)?;
        let mut codes = Vec::with_capacity(names.len());
        for name in names {
            let sym = named_keysym(name)
                .ok_or_else(|| X11Error::Unsupported(format!("unknown key: {name}")))?;
            let (code, _) = map
                .find(sym)
                .ok_or_else(|| X11Error::Unsupported(format!("keysym {sym:#x} not on keyboard")))?;
            codes.push(code);
        }
        for &code in &codes {
            self.fake(KEY_PRESS, code)?;
        }
        for &code in codes.iter().rev() {
            self.fake(KEY_RELEASE, code)?;
        }
        self.x11.conn.flush()?;
        Ok(())
    }

    pub fn command_key(&self, key: Key) -> Result<()> {
        match key {
            Key::Enter => self.key("Return"),
            Key::Tab => self.key("Tab"),
            Key::Escape => self.key("Escape"),
            Key::ArrowUp => self.key("Up"),
            Key::ArrowDown => self.key("Down"),
            Key::CtrlC => self.chord(&["Control_L", "c"]),
        }
    }

    /// Types text in small batches, stopping promptly if `generation` advances or the
    /// active window changes away from `expected_window`.
    ///
    /// Control characters (including line breaks) are replaced with spaces so typing
    /// never emits Enter. Returns `true` if all characters were typed.
    pub fn type_text(
        &self,
        text: &str,
        generation: &Generation,
        expected_generation: u64,
        expected_window: Window,
    ) -> Result<bool> {
        if !window_focused(self.x11, expected_window) {
            return Ok(false);
        }
        let mut unicode = self.unicode.borrow_mut();
        if unicode.is_none() {
            *unicode = Some(UnicodeMap::new(self.x11)?);
        }
        let map = unicode.as_mut().expect("Unicode map initialized");
        let shift_code = map.keymap.shift_code();
        let chars: Vec<char> = text.chars().map(sanitize_char).collect();

        for batch in chars.chunks(TYPE_BATCH_SIZE) {
            if !generation.is_current(expected_generation) {
                return Ok(false);
            }
            for &ch in batch {
                // Checked for every character, so a focus change stops typing
                // before the next key rather than after the rest of the batch.
                if !generation.is_current(expected_generation)
                    || !window_focused(self.x11, expected_window)
                {
                    let _ = self.x11.conn.flush();
                    return Ok(false);
                }
                let (code, shift) = map.code(ch)?;
                if shift {
                    let shift_kc = shift_code.ok_or_else(|| {
                        X11Error::Unsupported("Shift key missing from keyboard map".into())
                    })?;
                    self.fake(KEY_PRESS, shift_kc)?;
                    self.fake(KEY_PRESS, code)?;
                    self.fake(KEY_RELEASE, code)?;
                    self.fake(KEY_RELEASE, shift_kc)?;
                } else {
                    self.fake(KEY_PRESS, code)?;
                    self.fake(KEY_RELEASE, code)?;
                }
            }
            self.x11.conn.flush()?;
            thread::sleep(TYPE_BATCH_DELAY);
        }
        Ok(true)
    }

    fn fake(&self, kind: u8, detail: u8) -> Result<()> {
        self.x11
            .conn
            .xtest_fake_input(kind, detail, 0, self.x11.root, 0, 0, 0)?
            .check()?;
        Ok(())
    }

    fn tap_code(&self, map: &Keymap, code: u8, shift: bool) -> Result<()> {
        if shift {
            let shift_kc = map.shift_code().ok_or_else(|| {
                X11Error::Unsupported("Shift key missing from keyboard map".into())
            })?;
            self.fake(KEY_PRESS, shift_kc)?;
            self.fake(KEY_PRESS, code)?;
            self.fake(KEY_RELEASE, code)?;
            self.fake(KEY_RELEASE, shift_kc)?;
        } else {
            self.fake(KEY_PRESS, code)?;
            self.fake(KEY_RELEASE, code)?;
        }
        Ok(())
    }
}

fn sanitize_char(ch: char) -> char {
    if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
        ' '
    } else {
        ch
    }
}

fn current_active(x11: &X11) -> Window {
    active_window(&x11.conn, x11.root).unwrap_or(x11.root)
}

/// Whether `expected` still has keyboard focus. The active-window property and the X
/// input focus can update in either order when the user switches windows; checking
/// both stops typing at the first sign of a change. Focus must be on the expected
/// window or a child window (GTK focuses an input window inside its toplevel); root,
/// PointerRoot, None or another window all mean focus moved away.
fn window_focused(x11: &X11, expected: Window) -> bool {
    if current_active(x11) != expected {
        return false;
    }
    let Ok(cookie) = x11.conn.get_input_focus() else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    let focus = reply.focus;
    focus == expected || is_ancestor(x11, expected, focus)
}

/// Whether `ancestor` is `window` or one of its X parents.
fn is_ancestor(x11: &X11, ancestor: Window, mut window: Window) -> bool {
    for _ in 0..32 {
        if window == ancestor {
            return true;
        }
        if window == 0 || window == x11.root {
            return false;
        }
        let Ok(cookie) = x11.conn.query_tree(window) else {
            return false;
        };
        let Ok(tree) = cookie.reply() else {
            return false;
        };
        if tree.parent == window {
            return false;
        }
        window = tree.parent;
    }
    false
}

fn named_keysym(name: &str) -> Option<u32> {
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    let lowered = name.to_ascii_lowercase();
    Some(match lowered.as_str() {
        "return" | "enter" => 0xff0d,
        "tab" => 0xff09,
        "escape" | "esc" => 0xff1b,
        "space" => 0x0020,
        "backspace" => 0xff08,
        "delete" => 0xffff,
        "up" | "arrowup" => 0xff52,
        "down" | "arrowdown" => 0xff54,
        "left" | "arrowleft" => 0xff51,
        "right" | "arrowright" => 0xff53,
        "home" => 0xff50,
        "end" => 0xff57,
        "page_up" | "pageup" => 0xff55,
        "page_down" | "pagedown" => 0xff56,
        "insert" => 0xff63,
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        "control" | "ctrl" | "control_l" => 0xffe3,
        "control_r" => 0xffe4,
        "shift" | "shift_l" => KEYSYM_SHIFT_L,
        "shift_r" => KEYSYM_SHIFT_R,
        "alt" | "alt_l" => 0xffe9,
        "alt_r" => 0xffea,
        "super" | "super_l" | "meta" => 0xffeb,
        "super_r" => 0xffec,
        _ if lowered.chars().count() == 1 => Keysym::from_char(lowered.chars().next()?).into(),
        _ => return None,
    })
}

struct Keymap {
    min_keycode: Keycode,
    per_code: u8,
    keysyms: Vec<u32>,
}

impl Keymap {
    fn load(x11: &X11) -> Result<Self> {
        let setup = x11.conn.setup();
        let count = setup.max_keycode - setup.min_keycode + 1;
        let reply = x11
            .conn
            .get_keyboard_mapping(setup.min_keycode, count)?
            .reply()?;
        Ok(Self {
            min_keycode: setup.min_keycode,
            per_code: reply.keysyms_per_keycode,
            keysyms: reply.keysyms,
        })
    }

    fn row(&self, keycode: Keycode) -> &[u32] {
        let start = (keycode - self.min_keycode) as usize * self.per_code as usize;
        let end = start + self.per_code as usize;
        &self.keysyms[start..end]
    }

    fn find(&self, sym: u32) -> Option<(Keycode, bool)> {
        if self.per_code == 0 {
            return None;
        }
        let count = self.keysyms.len() / self.per_code as usize;
        for offset in 0..count {
            let code = self.min_keycode + offset as u8;
            let row = self.row(code);
            if row.first() == Some(&sym) {
                return Some((code, false));
            }
            if row.get(1) == Some(&sym) {
                return Some((code, true));
            }
        }
        None
    }

    fn shift_code(&self) -> Option<Keycode> {
        self.find(KEYSYM_SHIFT_L)
            .or_else(|| self.find(KEYSYM_SHIFT_R))
            .map(|(code, _)| code)
    }

    fn spare_keycodes(&self) -> Vec<(Keycode, Vec<u32>)> {
        if self.per_code == 0 {
            return Vec::new();
        }
        let count = self.keysyms.len() / self.per_code as usize;
        let mut spare = Vec::new();
        for offset in 0..count {
            let code = self.min_keycode + offset as u8;
            let row = self.row(code);
            if row.iter().all(|&v| v == 0) {
                spare.push((code, row.to_vec()));
            }
        }
        spare
    }
}

struct UnicodeMap<'a> {
    id: u64,
    display: Option<String>,
    x11: &'a X11,
    keymap: Keymap,
    resolved: HashMap<char, (Keycode, bool)>,
    spare: Vec<(Keycode, Vec<u32>)>,
    modified: Vec<(Keycode, Vec<u32>)>,
}

impl<'a> UnicodeMap<'a> {
    fn new(x11: &'a X11) -> Result<Self> {
        install_signal_handler();
        let keymap = Keymap::load(x11)?;
        let spare = keymap.spare_keycodes();
        Ok(Self {
            id: NEXT_MAP_ID.fetch_add(1, Ordering::Relaxed),
            display: x11.display_name().map(str::to_owned),
            x11,
            keymap,
            resolved: HashMap::new(),
            spare,
            modified: Vec::new(),
        })
    }

    fn code(&mut self, ch: char) -> Result<(Keycode, bool)> {
        if let Some(&cached) = self.resolved.get(&ch) {
            return Ok(cached);
        }
        let sym: u32 = Keysym::from_char(ch).into();
        if let Some(found) = self.keymap.find(sym) {
            self.resolved.insert(ch, found);
            return Ok(found);
        }
        let (code, original) = self
            .spare
            .pop()
            .ok_or_else(|| X11Error::Unsupported("no spare keycodes for Unicode input".into()))?;
        let mut row = vec![0; self.keymap.per_code as usize];
        row[0] = sym;
        // Duplicate into column 1 so XKB does not auto-lowercase uppercase keysyms
        // like 'É' when column 1 is NoSymbol.
        if row.len() > 1 {
            row[1] = sym;
        }
        register_mapping(MappingRestore {
            owner: self.id,
            display: self.display.clone(),
            code,
            per_code: self.keymap.per_code,
            original: original.clone(),
        });
        let result =
            match self
                .x11
                .conn
                .change_keyboard_mapping(1, code, self.keymap.per_code, &row)
            {
                Ok(cookie) => cookie.check().map_err(X11Error::from),
                Err(e) => Err(X11Error::from(e)),
            };
        if let Err(e) = result {
            remove_mapping(self.id, code);
            return Err(e);
        }
        self.modified.push((code, original));
        self.x11.conn.flush()?;
        // Ensure the server has processed the mapping change before emitting XTEST keys.
        let _ = self.x11.conn.get_input_focus()?.reply();
        self.resolved.insert(ch, (code, false));
        Ok((code, false))
    }
}

impl Drop for UnicodeMap<'_> {
    fn drop(&mut self) {
        if self.modified.is_empty() {
            remove_owner(self.id);
            return;
        }
        thread::sleep(RESTORE_SETTLE_DELAY);
        for (code, original) in self.modified.drain(..) {
            let _ = self
                .x11
                .conn
                .change_keyboard_mapping(1, code, self.keymap.per_code, &original);
        }
        let _ = self.x11.conn.flush();
        if let Ok(cookie) = self.x11.conn.get_input_focus() {
            let _ = cookie.reply();
        }
        remove_owner(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_newline_keys_and_control_chars_are_sanitized() {
        assert!(named_keysym("\n").is_none());
        assert!(named_keysym("\r").is_none());
        assert!(named_keysym("Return").is_some());
        assert_eq!(sanitize_char('\n'), ' ');
        assert_eq!(sanitize_char('\r'), ' ');
        assert_eq!(sanitize_char('\u{2028}'), ' ');
        assert_eq!(sanitize_char('\u{2029}'), ' ');
        assert_eq!(sanitize_char('ñ'), 'ñ');
    }
}
