//! XTEST pointer and keyboard input, including temporary Unicode key mappings.

use std::{cell::RefCell, collections::HashMap, thread, time::Duration};

use x11rb::{
    connection::Connection as _,
    protocol::{xproto::*, xtest::ConnectionExt as _},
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

/// Sends pointer, scroll, key, chord, and Unicode typing events through XTEST.
///
/// Any spare keycodes temporarily remapped for Unicode characters are restored when
/// this value is dropped.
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
        let mut unicode = self.unicode.borrow_mut();
        if unicode.is_none() {
            *unicode = Some(UnicodeMap::new(self.x11)?);
        }
        let map = unicode.as_mut().expect("Unicode map initialized");
        let shift_code = map.keymap.shift_code();
        let chars: Vec<char> = text.chars().map(sanitize_char).collect();

        for batch in chars.chunks(TYPE_BATCH_SIZE) {
            if !generation.is_current(expected_generation)
                || current_active(self.x11) != expected_window
            {
                return Ok(false);
            }
            for &ch in batch {
                if !generation.is_current(expected_generation) {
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
        let _cookie = self
            .x11
            .conn
            .xtest_fake_input(kind, detail, 0, self.x11.root, 0, 0, 0)?;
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
    x11: &'a X11,
    keymap: Keymap,
    resolved: HashMap<char, (Keycode, bool)>,
    spare: Vec<(Keycode, Vec<u32>)>,
    modified: Vec<(Keycode, Vec<u32>)>,
}

impl<'a> UnicodeMap<'a> {
    fn new(x11: &'a X11) -> Result<Self> {
        let keymap = Keymap::load(x11)?;
        let spare = keymap.spare_keycodes();
        Ok(Self {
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
        self.x11
            .conn
            .change_keyboard_mapping(1, code, self.keymap.per_code, &row)?
            .check()?;
        self.x11.conn.flush()?;
        // Ensure the server has processed the mapping change before emitting XTEST keys.
        let _ = self.x11.conn.get_input_focus()?.reply();
        self.modified.push((code, original));
        self.resolved.insert(ch, (code, false));
        Ok((code, false))
    }
}

impl Drop for UnicodeMap<'_> {
    fn drop(&mut self) {
        if self.modified.is_empty() {
            return;
        }
        for (code, original) in self.modified.drain(..) {
            let _ = self
                .x11
                .conn
                .change_keyboard_mapping(1, code, self.keymap.per_code, &original);
        }
        let _ = self.x11.conn.flush();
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
