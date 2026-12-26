//! Status icon showing Idle, Listening and Dictating, plus a quit item.
//!
//! The tray is optional: when no StatusNotifier host is running, [`spawn`] keeps the
//! service alive and the icon appears once the status area starts. A missing D-Bus
//! session or failure to start the tray service is an error and the rest of Dilo
//! keeps working.

use std::{
    sync::{Arc, mpsc},
    thread,
};

use ksni::{
    ToolTip, Tray,
    blocking::{Handle, TrayMethods},
    menu::{CheckmarkItem, MenuItem, StandardItem},
};

use crate::core::State;

/// Human name of a state, as shown by the icon and its menu.
pub fn label(state: State) -> &'static str {
    match state {
        State::Idle => "Idle",
        State::Listening => "Listening",
        State::Dictating => "Dictating",
    }
}

pub struct DiloTray {
    state: State,
    quit: Arc<dyn Fn() + Send + Sync>,
}

impl DiloTray {
    pub fn new(quit: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            state: State::Idle,
            quit: Arc::new(quit),
        }
    }

    pub fn state(&self) -> State {
        self.state
    }
}

fn status_item(label: &str, checked: bool) -> MenuItem<DiloTray> {
    CheckmarkItem {
        label: label.to_owned(),
        checked,
        enabled: false,
        ..Default::default()
    }
    .into()
}

impl Tray for DiloTray {
    fn id(&self) -> String {
        "dilo".into()
    }

    fn title(&self) -> String {
        format!("Dilo ({})", label(self.state))
    }

    fn icon_name(&self) -> String {
        match self.state {
            State::Idle => "audio-input-microphone".into(),
            State::Listening => "audio-input-microphone".into(),
            State::Dictating => "media-record".into(),
        }
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "Dilo".into(),
            description: format!("State: {}", label(self.state)),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            status_item("Idle", self.state == State::Idle),
            status_item("Listening", self.state == State::Listening),
            status_item("Dictating", self.state == State::Dictating),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|tray: &mut Self, _| (tray.quit)()),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// A running tray handle.
pub type TrayHandle = Handle<DiloTray>;

/// Starts the tray in the background. At login the status area may start after
/// Dilo; with SNI assumed available, the service waits for the watcher and host
/// instead of failing. An error means the service could not start at all, and Dilo
/// still runs.
pub fn spawn(quit: impl Fn() + Send + Sync + 'static) -> Result<TrayHandle, ksni::Error> {
    DiloTray::new(quit).assume_sni_available(true).spawn()
}

/// Starts a dedicated thread that owns the tray handle and applies state changes
/// sent through the returned channel. ksni's blocking update must not run inside
/// the IO thread's tokio runtime.
pub fn start(quit: impl Fn() + Send + Sync + 'static) -> Result<mpsc::Sender<State>, String> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("dilo-tray".into())
        .spawn(move || match spawn(quit) {
            Ok(handle) => {
                let (states, updates) = mpsc::channel();
                let _ = ready_tx.send(Ok(states));
                while let Ok(state) = updates.recv() {
                    set_state(&handle, state);
                }
                let _ = handle.shutdown();
            }
            Err(error) => {
                let _ = ready_tx.send(Err(error.to_string()));
            }
        })
        .map_err(|error| error.to_string())?;
    match ready_rx.recv() {
        Ok(result) => result,
        Err(_) => Err("the tray thread stopped before it was ready".to_owned()),
    }
}

/// Updates the state shown by the icon.
pub fn set_state(handle: &TrayHandle, state: State) {
    let _ = handle.update(|tray| tray.state = state);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_have_their_names() {
        assert_eq!(label(State::Idle), "Idle");
        assert_eq!(label(State::Listening), "Listening");
        assert_eq!(label(State::Dictating), "Dictating");
    }

    #[test]
    fn menu_marks_the_current_state_and_quits() {
        let quit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&quit);
        let mut tray = DiloTray::new(move || flag.store(true, std::sync::atomic::Ordering::SeqCst));
        tray.state = State::Listening;
        assert_eq!(tray.title(), "Dilo (Listening)");
        assert!(tray.tool_tip().description.contains("Listening"));

        let menu = tray.menu();
        let mut checked = Vec::new();
        let mut quit_item = None;
        for item in menu {
            match item {
                MenuItem::Checkmark(item) => {
                    assert!(!item.enabled);
                    if item.checked {
                        checked.push(item.label);
                    }
                }
                MenuItem::Standard(item) => {
                    assert_eq!(item.label, "Quit");
                    quit_item = Some(item.activate);
                }
                MenuItem::Separator => {}
                other => panic!("unexpected menu item: {other:?}"),
            }
        }
        assert_eq!(checked, ["Listening"]);
        let activate = quit_item.expect("quit item");
        activate(&mut tray, None);
        assert!(quit.load(std::sync::atomic::Ordering::SeqCst));
    }
}
