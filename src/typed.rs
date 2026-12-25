//! Key translation for the typed-command box. Pure functions.

use xkeysym::Keysym;

/// X11 state bits used while translating keys.
pub const SHIFT: u16 = 0x0001;
pub const LOCK: u16 = 0x0002;
pub const CONTROL: u16 = 0x0004;
pub const MOD1: u16 = 0x0008;
pub const MOD4: u16 = 0x0040;

const KEYSYM_BACKSPACE: u32 = 0xff08;
const KEYSYM_RETURN: u32 = 0xff0d;
const KEYSYM_ESCAPE: u32 = 0xff1b;
const KEYSYM_KP_ENTER: u32 = 0xff8d;
const KEYSYM_DELETE: u32 = 0xffff;

/// What a key press does to the box text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    Insert(char),
    Backspace,
    Clear,
    Enter,
    Escape,
    Ignore,
}

/// Snapshot of the X keyboard mapping, enough to translate key events.
#[derive(Clone, Debug)]
pub struct KeyLayout {
    min_keycode: u8,
    per_code: usize,
    keysyms: Vec<u32>,
}

impl KeyLayout {
    pub fn new(min_keycode: u8, per_code: u8, keysyms: Vec<u32>) -> Self {
        Self {
            min_keycode,
            per_code: per_code as usize,
            keysyms,
        }
    }

    /// Keysym for `keycode` under `state` (Shift and CapsLock only).
    pub fn keysym(&self, keycode: u8, state: u16) -> u32 {
        if self.per_code == 0 || keycode < self.min_keycode {
            return 0;
        }
        let start = (keycode - self.min_keycode) as usize * self.per_code;
        let Some(row) = self.keysyms.get(start..start + self.per_code) else {
            return 0;
        };
        let base = row[0];
        let shifted = state & SHIFT != 0;
        let caps = state & LOCK != 0;
        let letter = Keysym::new(base)
            .key_char()
            .is_some_and(|ch| ch.is_alphabetic());
        let column = usize::from(if caps && letter { !shifted } else { shifted });
        row.get(column)
            .copied()
            .filter(|&sym| sym != 0)
            .unwrap_or(base)
    }

    /// Translates a key press into an edit of the command text.
    pub fn action(&self, keycode: u8, state: u16) -> KeyAction {
        let sym = self.keysym(keycode, state);
        let ctrl = state & CONTROL != 0;
        match sym {
            KEYSYM_RETURN | KEYSYM_KP_ENTER => KeyAction::Enter,
            KEYSYM_ESCAPE => KeyAction::Escape,
            KEYSYM_BACKSPACE | KEYSYM_DELETE => KeyAction::Backspace,
            0x0075 | 0x0055 if ctrl => KeyAction::Clear,
            _ if state & (MOD1 | MOD4) != 0 => KeyAction::Ignore,
            _ if ctrl => KeyAction::Ignore,
            _ => match Keysym::new(sym).key_char() {
                Some(ch) if !ch.is_control() => KeyAction::Insert(ch),
                _ => KeyAction::Ignore,
            },
        }
    }
}

/// Applies a key action to the box text and reports whether the box stays open.
/// `Enter` and `Escape` close it.
pub fn apply(text: &mut String, action: KeyAction) -> bool {
    match action {
        KeyAction::Insert(ch) => {
            if text.chars().count() < 512 {
                text.push(ch);
            }
            true
        }
        KeyAction::Backspace => {
            text.pop();
            true
        }
        KeyAction::Clear => {
            text.clear();
            true
        }
        KeyAction::Enter | KeyAction::Escape => false,
        KeyAction::Ignore => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> KeyLayout {
        // keycode 10: '1' / '!', 38: 'a' / 'A', 65: space, 36: Return
        let mut keysyms = vec![0u32; 70 * 2];
        keysyms[(10 - 8) * 2] = b'1' as u32;
        keysyms[(10 - 8) * 2 + 1] = b'!' as u32;
        keysyms[(38 - 8) * 2] = b'a' as u32;
        keysyms[(38 - 8) * 2 + 1] = b'A' as u32;
        keysyms[(65 - 8) * 2] = 0x20;
        keysyms[(36 - 8) * 2] = KEYSYM_RETURN;
        KeyLayout::new(8, 2, keysyms)
    }

    #[test]
    fn shift_and_caps_translate_letters_but_not_digits() {
        let layout = layout();
        assert_eq!(layout.action(38, 0), KeyAction::Insert('a'));
        assert_eq!(layout.action(38, SHIFT), KeyAction::Insert('A'));
        assert_eq!(layout.action(38, LOCK), KeyAction::Insert('A'));
        assert_eq!(layout.action(38, LOCK | SHIFT), KeyAction::Insert('a'));
        assert_eq!(layout.action(10, SHIFT), KeyAction::Insert('!'));
        assert_eq!(layout.action(10, LOCK), KeyAction::Insert('1'));
    }

    #[test]
    fn control_and_special_keys_are_handled() {
        let layout = layout();
        assert_eq!(layout.action(36, 0), KeyAction::Enter);
        assert_eq!(layout.action(38, CONTROL), KeyAction::Ignore);
        let mut text = "etiquetas".to_owned();
        assert!(!apply(&mut text, KeyAction::Enter));
        assert!(apply(&mut text, KeyAction::Backspace));
        assert_eq!(text, "etiqueta");
        assert!(apply(&mut text, KeyAction::Clear));
        assert!(text.is_empty());
    }
}
