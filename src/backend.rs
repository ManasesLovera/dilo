//! The desktop interface: how Dilo sees windows, draws and sends input.
//!
//! The interface is the message pair [`DesktopRequest`] and [`DesktopEvent`]. A
//! backend is the body of one thread that serves them until the request channel
//! closes; [`Backend`] picks it at startup from the kind of session. The core and
//! the event loop never talk to a display server themselves.
//!
//! Every backend must follow these rules:
//!
//! - Send exactly one answer to [`Link::ready`]. Before a successful one, send the
//!   first [`DesktopEvent::ActiveWindow`].
//! - Serve requests strictly in order, and answer each `ShowLabels`, `OpenBox` and
//!   `Perform` with one of `Done`, `Cancelled`, `UseHerdr` or `Notice`.
//! - Compare the request's generation with [`Link::generation`] before acting, and
//!   again before every typed character. Stale work is answered with `Cancelled`.
//! - Stop typing as soon as the expected window loses focus.
//! - Never press Enter except for [`Key::Enter`](crate::command::Key::Enter), and
//!   never log typed text.
//! - After a focus, move or resize change send `ActiveWindow`, then `WindowChanged`.
//! - Undo everything (key grabs, key maps, windows) before the thread returns.

use std::{
    env,
    sync::mpsc::{Receiver, Sender, SyncSender},
};

use crate::{
    command::Tab,
    config::{Chord, Config},
    core::{Generation, is_terminal_class},
    gnome, herdr,
    messages::{
        ActiveWindowInfo, DesktopEvent, DesktopRequest, Event as CoreEvent, Incoming, Notice,
    },
    x11,
};

/// The kind of graphical session Dilo was started in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Session {
    X11,
    GnomeWayland,
    /// Another Wayland desktop, with its `XDG_CURRENT_DESKTOP` (possibly empty).
    OtherWayland(String),
}

impl Session {
    /// Reads the session from the environment.
    pub fn from_env() -> Self {
        Self::detect(
            env::var("XDG_SESSION_TYPE").ok().as_deref(),
            env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
            env::var_os("WAYLAND_DISPLAY").is_some_and(|name| !name.is_empty()),
        )
    }

    /// `session_type` is `XDG_SESSION_TYPE` and `current_desktop` is the
    /// colon-separated `XDG_CURRENT_DESKTOP`.
    ///
    /// `startx` keeps the type of its text console (`tty`) and some setups set none,
    /// so for anything but `x11` and `wayland` only `wayland_display`, whether
    /// `WAYLAND_DISPLAY` is set, tells the two apart.
    pub fn detect(
        session_type: Option<&str>,
        current_desktop: Option<&str>,
        wayland_display: bool,
    ) -> Self {
        let session_type = session_type.unwrap_or_default().trim();
        let wayland = if session_type.eq_ignore_ascii_case("x11") {
            false
        } else {
            session_type.eq_ignore_ascii_case("wayland") || wayland_display
        };
        if !wayland {
            return Self::X11;
        }
        let desktop = current_desktop.unwrap_or_default().trim();
        if desktop
            .split(':')
            .any(|name| name.trim().eq_ignore_ascii_case("gnome"))
        {
            Self::GnomeWayland
        } else {
            Self::OtherWayland(desktop.to_owned())
        }
    }
}

/// The implementation of the desktop interface in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    X11,
    /// GNOME Shell on Wayland, through the Dilo extension.
    Gnome,
}

impl Backend {
    /// Picks the backend for `session`, or explains why there is none.
    pub fn for_session(session: &Session) -> Result<Self, String> {
        match session {
            Session::X11 => Ok(Self::X11),
            Session::GnomeWayland => Ok(Self::Gnome),
            Session::OtherWayland(desktop) if desktop.is_empty() => Err(
                "this Wayland desktop is not supported; use GNOME or an Xfce (X11) session"
                    .to_owned(),
            ),
            Session::OtherWayland(desktop) => Err(format!(
                "the Wayland desktop {desktop:?} is not supported; use GNOME or an Xfce (X11) session"
            )),
        }
    }

    /// Name for error messages.
    pub fn name(self) -> &'static str {
        match self {
            Self::X11 => "X11",
            Self::Gnome => "GNOME",
        }
    }

    pub fn thread_name(self) -> &'static str {
        match self {
            Self::X11 => "dilo-x11",
            Self::Gnome => "dilo-gnome",
        }
    }

    /// Serves `link` on the current thread until its request channel closes.
    pub fn run(self, link: Link) {
        match self {
            Self::X11 => x11::backend::run(link),
            Self::Gnome => gnome::backend::run(link),
        }
    }
}

/// Everything a backend thread gets from the runtime.
pub struct Link {
    pub requests: Receiver<DesktopRequest>,
    pub events: Events,
    pub generation: Generation,
    pub config: Config,
    /// Answered once: the backend is ready, or why it cannot start.
    pub ready: SyncSender<Result<(), String>>,
}

/// Sends desktop events into the core's queue.
#[derive(Clone, Debug)]
pub struct Events(Sender<Incoming>);

impl Events {
    pub fn new(incoming: Sender<Incoming>) -> Self {
        Self(incoming)
    }

    /// Never blocks. Does nothing if the event loop already stopped.
    pub fn send(&self, event: DesktopEvent) {
        let _ = self.0.send(Incoming::Core(CoreEvent::Desktop(event)));
    }

    /// Stops Dilo because the desktop connection is gone for good.
    pub fn quit(&self) {
        let _ = self.0.send(Incoming::Quit);
    }
}

/// How to carry out a tab command in the active window.
pub(crate) enum TabKeys {
    /// Press these keys together.
    Chord(Chord),
    /// The active terminal runs herdr; the tab action belongs to herdr.
    UseHerdr,
    /// The terminal may run herdr, so do nothing and show this notice.
    Notice(Notice),
}

pub(crate) fn tab_keys(config: &Config, active: &ActiveWindowInfo, tab: Tab) -> TabKeys {
    if is_terminal_class(&active.class) {
        match herdr::detect(active.pid) {
            herdr::Presence::Active => return TabKeys::UseHerdr,
            herdr::Presence::Uncertain => return TabKeys::Notice(Notice::HerdrUncertain),
            herdr::Presence::Absent => {}
        }
    }
    let keys = config.keys_for(&active.class);
    TabKeys::Chord(match tab {
        Tab::Next => keys.next_tab.clone(),
        Tab::Previous => keys.previous_tab.clone(),
        Tab::Close => keys.close_tab.clone(),
    })
}

/// X keysym names of a chord, modifiers first.
pub(crate) fn chord_names(chord: &Chord) -> Vec<String> {
    let mut names = Vec::new();
    if chord.ctrl {
        names.push("Control_L".into());
    }
    if chord.shift {
        names.push("Shift_L".into());
    }
    if chord.alt {
        names.push("Alt_L".into());
    }
    if chord.logo {
        names.push("Super_L".into());
    }
    names.push(chord.key.clone());
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_sessions_use_x11_whatever_the_desktop() {
        for desktop in [None, Some("XFCE"), Some("ubuntu:GNOME")] {
            assert_eq!(Session::detect(Some("x11"), desktop, false), Session::X11);
        }
        // An explicit type wins over a leftover WAYLAND_DISPLAY.
        assert_eq!(
            Session::detect(Some("X11"), Some("XFCE"), true),
            Session::X11
        );
        assert_eq!(Backend::for_session(&Session::X11), Ok(Backend::X11));
    }

    #[test]
    fn startx_and_unknown_types_stay_on_x11_without_a_wayland_display() {
        for session_type in [None, Some(""), Some("tty"), Some("unspecified")] {
            assert_eq!(
                Session::detect(session_type, Some("XFCE"), false),
                Session::X11
            );
            assert_eq!(
                Session::detect(session_type, Some("GNOME"), true),
                Session::GnomeWayland
            );
        }
    }

    #[test]
    fn gnome_is_one_whole_entry_of_the_desktop_list() {
        for desktop in ["GNOME", "gnome", "ubuntu:GNOME", "GNOME-Classic:GNOME"] {
            assert_eq!(
                Session::detect(Some("wayland"), Some(desktop), true),
                Session::GnomeWayland
            );
        }
        for desktop in ["KDE", "sway", "GNOME-Flashback", "X-NotGNOME"] {
            assert_eq!(
                Session::detect(Some("wayland"), Some(desktop), true),
                Session::OtherWayland(desktop.into())
            );
        }
        assert_eq!(
            Session::detect(Some("wayland"), None, false),
            Session::OtherWayland(String::new())
        );
    }

    #[test]
    fn gnome_has_a_backend_and_other_wayland_desktops_give_clear_errors() {
        assert_eq!(
            Backend::for_session(&Session::GnomeWayland),
            Ok(Backend::Gnome)
        );
        let kde = Backend::for_session(&Session::OtherWayland("KDE".into())).unwrap_err();
        assert!(kde.contains("\"KDE\" is not supported"));
        let unknown = Backend::for_session(&Session::OtherWayland(String::new())).unwrap_err();
        assert!(unknown.contains("this Wayland desktop is not supported"));
    }
}
