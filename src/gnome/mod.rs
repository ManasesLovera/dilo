//! GNOME on Wayland: the Rust side of `docs/gnome-dbus.md`.

pub mod backend;
pub(crate) mod protocol;

/// UUID of the Dilo extension for GNOME Shell.
pub const EXTENSION_UUID: &str = "dilo@manaseslovera.com";
