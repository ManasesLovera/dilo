//! Dilo, a voice remote control for the Linux desktop. See `PLAN.md`.

#![forbid(unsafe_code)]

pub mod app;
pub mod audio;
pub mod backend;
pub mod browser;
pub mod command;
pub mod config;
pub mod core;
pub mod desktop;
pub mod gnome;
pub mod herdr;
pub mod ipc;
pub mod labels;
pub mod logo;
pub mod messages;
pub mod metrics;
pub mod numbers;
pub mod stt;
pub mod tray;
pub mod typed;
pub mod vad;
pub mod widget;
pub mod x11;
