//! X11 connection, active-window metadata, monitors, and global Super+Space grab.

use std::fmt;

use x11rb::{
    connection::{Connection as _, RequestConnection},
    errors::{ConnectionError, ReplyError, ReplyOrIdError},
    protocol::{
        ErrorKind, Event,
        randr::ConnectionExt as _,
        xproto::{ConnectionExt as _, *},
    },
    rust_connection::RustConnection,
};

use crate::labels::Rect;

pub(crate) mod backend;
pub mod input;
pub mod overlay;
pub mod widget;

const KEYSYM_SPACE: u32 = 0x0020;
const KEYSYM_SUPER_L: u32 = 0xffeb;
const KEYSYM_SUPER_R: u32 = 0xffec;
const KEYSYM_NUM_LOCK: u32 = 0xff7f;
const KEYSYM_CAPS_LOCK: u32 = 0xffe5;
const KEYSYM_SHIFT_LOCK: u32 = 0xffe6;

pub type Result<T> = std::result::Result<T, X11Error>;

#[derive(Debug)]
pub enum X11Error {
    Connect(String),
    Reply(String),
    HotkeyTaken,
    MissingExtension(&'static str),
    Unsupported(String),
}

impl fmt::Display for X11Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(e) => write!(f, "cannot connect to X11: {e}"),
            Self::Reply(e) => f.write_str(e),
            Self::HotkeyTaken => {
                f.write_str("Super+Space is already grabbed by another application")
            }
            Self::MissingExtension(name) => write!(f, "X11 server does not provide {name}"),
            Self::Unsupported(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for X11Error {}

impl From<ReplyError> for X11Error {
    fn from(e: ReplyError) -> Self {
        Self::Reply(e.to_string())
    }
}

impl From<ReplyOrIdError> for X11Error {
    fn from(e: ReplyOrIdError) -> Self {
        Self::Reply(e.to_string())
    }
}

impl From<ConnectionError> for X11Error {
    fn from(e: ConnectionError) -> Self {
        Self::Reply(e.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: Window,
    pub class: String,
    pub geometry: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Monitor {
    pub name: String,
    pub geometry: Rect,
    pub primary: bool,
}

/// Active X11 connection owning the global `Super+Space` passive grab.
pub struct X11 {
    pub(crate) conn: RustConnection,
    pub(crate) screen_num: usize,
    pub(crate) root: Window,
    active: Window,
    space: Keycode,
    super_mask: u16,
    grabbed_masks: Vec<u16>,
    has_randr: bool,
    display: Option<String>,
}

impl X11 {
    /// Connects to the display named by `DISPLAY`.
    pub fn connect() -> Result<Self> {
        Self::connect_display(None)
    }

    /// Connects to `display`, or to `DISPLAY` when it is `None`.
    ///
    /// Passing an explicit display name lets tests and the signal-restore path avoid
    /// touching an ambient display.
    pub fn connect_display(display: Option<&str>) -> Result<Self> {
        let (conn, screen_num) =
            RustConnection::connect(display).map_err(|e| X11Error::Connect(e.to_string()))?;
        let root = conn.setup().roots[screen_num].root;

        for (ext, name) in [
            (x11rb::protocol::shape::X11_EXTENSION_NAME, "SHAPE"),
            (x11rb::protocol::xfixes::X11_EXTENSION_NAME, "XFixes"),
            (x11rb::protocol::xtest::X11_EXTENSION_NAME, "XTEST"),
        ] {
            if conn.extension_information(ext)?.is_none() {
                return Err(X11Error::MissingExtension(name));
            }
        }
        let has_randr = conn
            .extension_information(x11rb::protocol::randr::X11_EXTENSION_NAME)?
            .is_some();

        let (space, super_mask, lock_masks) = resolve_hotkey_binding(&conn)?;
        let active = active_window(&conn, root).unwrap_or(root);

        let mut x11 = Self {
            conn,
            screen_num,
            root,
            active,
            space,
            super_mask,
            grabbed_masks: Vec::new(),
            has_randr,
            display: display.map(str::to_owned),
        };
        x11.grab_hotkey(&lock_masks)?;
        Ok(x11)
    }

    pub(crate) fn display_name(&self) -> Option<&str> {
        self.display.as_deref()
    }

    pub fn active_window_id(&self) -> Window {
        self.active
    }

    pub fn refresh_active(&mut self) -> Result<Option<WindowInfo>> {
        let id = active_window(&self.conn, self.root).unwrap_or(self.root);
        self.active = id;
        if id == self.root {
            Ok(None)
        } else {
            self.window_info(id).map(Some)
        }
    }

    pub fn window_info(&self, id: Window) -> Result<WindowInfo> {
        let class_atom = self.atom(b"WM_CLASS")?;
        let bytes = self
            .conn
            .get_property(false, id, class_atom, AtomEnum::STRING, 0, u32::MAX)?
            .reply()?
            .value;
        let class = bytes
            .split(|x| *x == 0)
            .rfind(|x| !x.is_empty())
            .map(|x| String::from_utf8_lossy(x).into_owned())
            .unwrap_or_default();

        let g = self.conn.get_geometry(id)?.reply()?;
        let p = self
            .conn
            .translate_coordinates(id, self.root, 0, 0)?
            .reply()?;
        let mut x = p.dst_x as i32;
        let mut y = p.dst_y as i32;
        let mut width = g.width as u32;
        let mut height = g.height as u32;

        if let Ok(extents_atom) = self.atom(b"_GTK_FRAME_EXTENTS")
            && let Ok(cookie) =
                self.conn
                    .get_property(false, id, extents_atom, AtomEnum::CARDINAL, 0, 4)
            && let Ok(reply) = cookie.reply()
            && reply.format == 32
            && let Some(values) = reply.value32()
        {
            let extents: Vec<u32> = values.collect();
            if extents.len() == 4 {
                x = x.saturating_add_unsigned(extents[0]);
                y = y.saturating_add_unsigned(extents[2]);
                width = width.saturating_sub(extents[0].saturating_add(extents[1]));
                height = height.saturating_sub(extents[2].saturating_add(extents[3]));
            }
        }

        Ok(WindowInfo {
            id,
            class,
            geometry: Rect {
                x,
                y,
                width,
                height,
            },
        })
    }

    /// The `_NET_WM_PID` of a window, if the application set it.
    pub fn window_pid(&self, id: Window) -> Result<Option<u32>> {
        let atom = self.atom(b"_NET_WM_PID")?;
        if atom == 0 {
            return Ok(None);
        }
        let reply = self
            .conn
            .get_property(false, id, atom, AtomEnum::CARDINAL, 0, 1)?
            .reply()?;
        Ok(if reply.format == 32 {
            reply.value32().and_then(|mut values| values.next())
        } else {
            None
        })
    }

    /// Root-window rectangle, used when there is no active window.
    pub fn root_geometry(&self) -> Result<Rect> {
        let geometry = self.conn.get_geometry(self.root)?.reply()?;
        Ok(Rect {
            x: 0,
            y: 0,
            width: geometry.width as u32,
            height: geometry.height as u32,
        })
    }

    pub fn monitors(&self) -> Result<Vec<Monitor>> {
        let mut out = Vec::new();
        if self.has_randr
            && let Ok(cookie) = self.conn.randr_get_monitors(self.root, true)
            && let Ok(reply) = cookie.reply()
        {
            for m in reply.monitors {
                let name = String::from_utf8_lossy(&self.conn.get_atom_name(m.name)?.reply()?.name)
                    .into_owned();
                out.push(Monitor {
                    name,
                    geometry: Rect {
                        x: m.x as i32,
                        y: m.y as i32,
                        width: m.width as u32,
                        height: m.height as u32,
                    },
                    primary: m.primary,
                });
            }
        }
        if out.is_empty() {
            let s = &self.conn.setup().roots[self.screen_num];
            out.push(Monitor {
                name: "screen".into(),
                geometry: Rect {
                    x: 0,
                    y: 0,
                    width: s.width_in_pixels as u32,
                    height: s.height_in_pixels as u32,
                },
                primary: true,
            });
        }
        Ok(out)
    }

    pub fn next_event(&self) -> Result<Event> {
        self.conn.wait_for_event().map_err(Into::into)
    }

    /// Returns an event that is already queued without blocking.
    pub fn poll_event(&self) -> Result<Option<Event>> {
        self.conn.poll_for_event().map_err(Into::into)
    }

    pub fn is_hotkey(&self, event: &Event) -> bool {
        matches!(
            event,
            Event::KeyPress(k)
                if k.detail == self.space && (u16::from(k.state) & self.super_mask) != 0
        )
    }

    fn atom(&self, name: &[u8]) -> Result<Atom> {
        Ok(self.conn.intern_atom(false, name)?.reply()?.atom)
    }

    fn grab_hotkey(&mut self, lock_masks: &[u16]) -> Result<()> {
        let masks = modifier_combinations(self.super_mask, lock_masks);
        for mask in masks {
            let result = self
                .conn
                .grab_key(
                    false,
                    self.root,
                    mask.into(),
                    self.space,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?
                .check();
            match result {
                Ok(()) => self.grabbed_masks.push(mask),
                Err(ReplyError::X11Error(ref x)) if x.error_kind == ErrorKind::Access => {
                    self.ungrab_all();
                    return Err(X11Error::HotkeyTaken);
                }
                Err(e) => {
                    self.ungrab_all();
                    return Err(e.into());
                }
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    fn ungrab_all(&mut self) {
        for mask in self.grabbed_masks.drain(..) {
            let _ = self.conn.ungrab_key(self.space, self.root, mask.into());
        }
        let _ = self.conn.flush();
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        self.ungrab_all();
    }
}

pub(crate) fn active_window<C: RequestConnection>(conn: &C, root: Window) -> Option<Window> {
    let atom = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let id = conn
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()?;
    (id != 0).then_some(id)
}

fn modifier_combinations(base: u16, lock_masks: &[u16]) -> Vec<u16> {
    let mut masks = vec![base];
    for &lock in lock_masks {
        if lock == 0 {
            continue;
        }
        let prior = masks.clone();
        for existing in prior {
            masks.push(existing | lock);
        }
    }
    masks.sort_unstable();
    masks.dedup();
    masks
}

fn resolve_hotkey_binding(conn: &RustConnection) -> Result<(Keycode, u16, Vec<u16>)> {
    let setup = conn.setup();
    let keycode_count = setup.max_keycode - setup.min_keycode + 1;
    let mapping = conn
        .get_keyboard_mapping(setup.min_keycode, keycode_count)?
        .reply()?;
    let per_code = mapping.keysyms_per_keycode as usize;
    if per_code == 0 {
        return Err(X11Error::Unsupported(
            "keyboard mapping has zero keysyms per keycode".into(),
        ));
    }

    let mut space = None;
    for keycode in setup.min_keycode..=setup.max_keycode {
        let start = (keycode - setup.min_keycode) as usize * per_code;
        let row = &mapping.keysyms[start..start + per_code];
        if row.contains(&KEYSYM_SPACE) {
            space = Some(keycode);
            break;
        }
    }
    let space = space.ok_or_else(|| X11Error::Unsupported("Space key missing".into()))?;

    let mods = conn.get_modifier_mapping()?.reply()?;
    let per_mod = mods.keycodes_per_modifier() as usize;
    if per_mod == 0 {
        return Err(X11Error::Unsupported(
            "modifier mapping has zero keycodes per modifier".into(),
        ));
    }

    let mut super_mask = None;
    let mut lock_masks = Vec::new();
    for (idx, keycode) in mods.keycodes.iter().copied().enumerate() {
        if keycode == 0 || keycode < setup.min_keycode || keycode > setup.max_keycode {
            continue;
        }
        let mod_index = idx / per_mod;
        if mod_index >= 8 {
            continue;
        }
        let bit = 1u16 << mod_index;
        let start = (keycode - setup.min_keycode) as usize * per_code;
        let row = &mapping.keysyms[start..start + per_code];
        if row.contains(&KEYSYM_SUPER_L) || row.contains(&KEYSYM_SUPER_R) {
            super_mask = Some(bit);
        }
        if row.contains(&KEYSYM_NUM_LOCK)
            || row.contains(&KEYSYM_CAPS_LOCK)
            || row.contains(&KEYSYM_SHIFT_LOCK)
        {
            lock_masks.push(bit);
        }
    }

    let super_mask =
        super_mask.ok_or_else(|| X11Error::Unsupported("Super key missing from modmap".into()))?;
    lock_masks.sort_unstable();
    lock_masks.dedup();
    Ok((space, super_mask, lock_masks))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_combinations_include_caps_and_num_lock() {
        let combos = modifier_combinations(1 << 6, &[1 << 1, 1 << 4]);
        assert_eq!(
            combos,
            vec![
                1 << 6,
                (1 << 6) | (1 << 1),
                (1 << 6) | (1 << 4),
                (1 << 6) | (1 << 1) | (1 << 4),
            ]
        );
    }
}
