//! X11 connection, active window and hotkey.
//!
//! Empty stub: the X11 task fills it. The thread serves
//! [`X11Request`](crate::messages::X11Request) in order and sends
//! [`X11Event`](crate::messages::X11Event).

pub mod input;
pub mod overlay;
