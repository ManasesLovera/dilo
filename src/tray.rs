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
    Icon, ToolTip, Tray,
    blocking::{Handle, TrayMethods},
    menu::{CheckmarkItem, MenuItem, StandardItem},
};

use crate::core::State;

/// Source of the tray icon: the exact pixel art grid, embedded at build time.
const LOGO_MAP: &str = include_str!("../assets/logo/logo.map");
const LOGO_SIZE: usize = 32;

/// Converts one symbol of `assets/logo/logo.map` to ARGB32 bytes.
const fn symbol_argb(symbol: u8) -> [u8; 4] {
    match symbol {
        b'.' => [0x00, 0x00, 0x00, 0x00],
        b'K' => [0xFF, 0x14, 0x21, 0x3D],
        b'W' => [0xFF, 0xFF, 0xFF, 0xFF],
        b'n' => [0xFF, 0x8E, 0x9D, 0xB5],
        b'O' => [0xFF, 0xFF, 0x91, 0x42],
        b'l' => [0xFF, 0xFF, 0xC7, 0x9A],
        b'o' => [0xFF, 0xD4, 0x65, 0x1E],
        b'c' => [0xFF, 0xFF, 0x5D, 0x5D],
        b'M' => [0xFF, 0x5B, 0x6B, 0x86],
        _ => panic!("unsupported symbol in assets/logo/logo.map"),
    }
}

/// Expands the map to ARGB32 network byte order pixels at compile time.
const fn parse_logo(map: &[u8]) -> [u8; LOGO_SIZE * LOGO_SIZE * 4] {
    let mut pixels = [0u8; LOGO_SIZE * LOGO_SIZE * 4];
    let mut column = 0;
    let mut row = 0;
    let mut i = 0;
    while i < map.len() {
        let symbol = map[i];
        if symbol == b'\n' {
            assert!(column == LOGO_SIZE, "logo.map rows must be 32 pixels wide");
            column = 0;
            row += 1;
        } else {
            assert!(row < LOGO_SIZE, "logo.map must have 32 rows");
            assert!(column < LOGO_SIZE, "logo.map rows must be 32 pixels wide");
            let argb = symbol_argb(symbol);
            let offset = (row * LOGO_SIZE + column) * 4;
            pixels[offset] = argb[0];
            pixels[offset + 1] = argb[1];
            pixels[offset + 2] = argb[2];
            pixels[offset + 3] = argb[3];
            column += 1;
        }
        i += 1;
    }
    assert!(
        row == LOGO_SIZE && column == 0,
        "logo.map must have 32 rows"
    );
    pixels
}

const LOGO_PIXELS: [u8; LOGO_SIZE * LOGO_SIZE * 4] = parse_logo(LOGO_MAP.as_bytes());

/// The same Dilo pixel art logo in every state; state stays in title, tooltip and menu.
fn logo_icon() -> Icon {
    Icon {
        width: LOGO_SIZE as i32,
        height: LOGO_SIZE as i32,
        data: LOGO_PIXELS.to_vec(),
    }
}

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

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![logo_icon()]
    }

    /// Fallback for hosts that ignore `IconPixmap`.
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
    fn icon_pixmap_matches_logo_map() {
        let map = include_str!("../assets/logo/logo.map");
        let rows: Vec<&str> = map.lines().collect();
        assert_eq!(rows.len(), LOGO_SIZE);

        let tray = DiloTray::new(|| {});
        let icons = tray.icon_pixmap();
        assert_eq!(icons.len(), 1);
        let icon = &icons[0];
        assert_eq!((icon.width, icon.height), (32, 32));
        assert_eq!(icon.data.len(), LOGO_SIZE * LOGO_SIZE * 4);

        for (y, row) in rows.iter().enumerate() {
            assert_eq!(row.len(), LOGO_SIZE, "row {y}");
            for (x, symbol) in row.bytes().enumerate() {
                let expected = match symbol {
                    b'.' => [0x00, 0x00, 0x00, 0x00],
                    b'K' => [0xFF, 0x14, 0x21, 0x3D],
                    b'W' => [0xFF, 0xFF, 0xFF, 0xFF],
                    b'n' => [0xFF, 0x8E, 0x9D, 0xB5],
                    b'O' => [0xFF, 0xFF, 0x91, 0x42],
                    b'l' => [0xFF, 0xFF, 0xC7, 0x9A],
                    b'o' => [0xFF, 0xD4, 0x65, 0x1E],
                    b'c' => [0xFF, 0xFF, 0x5D, 0x5D],
                    b'M' => [0xFF, 0x5B, 0x6B, 0x86],
                    other => panic!("unexpected symbol {:?} at ({x}, {y})", other as char),
                };
                let offset = (y * LOGO_SIZE + x) * 4;
                assert_eq!(
                    &icon.data[offset..offset + 4],
                    &expected,
                    "pixel ({x}, {y}) for {:?}",
                    symbol as char
                );
            }
        }
    }

    #[test]
    fn every_state_shows_its_name_and_the_same_icon() {
        let mut tray = DiloTray::new(|| {});
        let mut first_data = None;
        for state in [State::Idle, State::Listening, State::Dictating] {
            tray.state = state;
            let name = label(state);
            assert!(tray.title().contains(name), "title for {name}");
            assert!(
                tray.tool_tip().description.contains(name),
                "tooltip for {name}"
            );
            let checked: Vec<_> = tray
                .menu()
                .into_iter()
                .filter_map(|item| match item {
                    MenuItem::Checkmark(item) if item.checked => Some(item.label),
                    _ => None,
                })
                .collect();
            assert_eq!(checked, [name]);
            assert!(
                !tray.icon_name().is_empty(),
                "fallback icon name for {name}"
            );

            let icons = tray.icon_pixmap();
            assert_eq!(icons.len(), 1);
            assert_eq!((icons[0].width, icons[0].height), (32, 32));
            match &first_data {
                Some(data) => assert_eq!(&icons[0].data, data, "icon changed in {name}"),
                None => first_data = Some(icons[0].data.clone()),
            }
        }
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
