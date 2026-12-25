//! X11 acceptance tests. Run under a private Xvfb/xfwm4 display (`DISPLAY` set,
//! `WAYLAND_DISPLAY` unset). Skips cleanly when `DISPLAY` is absent.

use std::{
    process::Command,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use dilo::{
    core::Generation,
    labels::{Label, Target},
    x11::{X11, X11Error, input::Input, overlay::Overlay},
};
use x11rb::{
    COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME,
    connection::Connection as _,
    protocol::{Event, xproto::*},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};
use xkeysym::Keysym;

// Serialize tests because they share the Xvfb display's hotkey grab, active window, and keymap.
static X11_LOCK: Mutex<()> = Mutex::new(());

fn lock_x11() -> std::sync::MutexGuard<'static, ()> {
    X11_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn x11_available() -> Option<(RustConnection, usize)> {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("skipping X11 acceptance test: DISPLAY is unset");
        return None;
    }
    match RustConnection::connect(None) {
        Ok(c) => Some(c),
        Err(err) => {
            eprintln!("skipping X11 acceptance test: cannot connect to X11 ({err})");
            None
        }
    }
}

fn set_active_window(conn: &RustConnection, root: Window, target: Window) {
    let active = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property32(PropMode::REPLACE, root, active, AtomEnum::WINDOW, &[target])
        .unwrap()
        .check()
        .unwrap();
    conn.set_input_focus(InputFocus::PARENT, target, CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
}

fn create_test_window(
    conn: &RustConnection,
    root: Window,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    event_mask: EventMask,
) -> Window {
    let win = conn.generate_id().unwrap();
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        win,
        root,
        x,
        y,
        width,
        height,
        0,
        WindowClass::INPUT_OUTPUT,
        COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(event_mask),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(win).unwrap().check().unwrap();
    conn.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if let Ok(attrs) = conn.get_window_attributes(win).unwrap().reply()
            && attrs.map_state == MapState::VIEWABLE
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    win
}

fn drain_events(conn: &RustConnection) {
    while conn.poll_for_event().unwrap().is_some() {}
}

fn snapshot_keymap(conn: &RustConnection) -> (u8, Vec<u32>) {
    let setup = conn.setup();
    let reply = conn
        .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)
        .unwrap()
        .reply()
        .unwrap();
    (reply.keysyms_per_keycode, reply.keysyms)
}

fn decode_typed_keys(conn: &RustConnection, timeout: Duration) -> (String, bool) {
    let setup = conn.setup();
    let mut map = snapshot_keymap(conn);
    let mut out = String::new();
    let mut saw_return = false;
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        match conn.poll_for_event().unwrap() {
            Some(Event::MappingNotify(_)) => {
                map = snapshot_keymap(conn);
            }
            Some(Event::KeyPress(e)) => {
                let per = map.0 as usize;
                let start = (e.detail - setup.min_keycode) as usize * per;
                let col = usize::from(e.state.contains(KeyButMask::SHIFT));
                let sym = map.1.get(start + col).copied().unwrap_or(0);
                if sym == 0xff0d || sym == 0xff8d {
                    saw_return = true;
                }
                if let Some(ch) = Keysym::new(sym).key_char() {
                    out.push(ch);
                }
            }
            Some(_) => {}
            None => thread::sleep(Duration::from_millis(2)),
        }
    }
    (out, saw_return)
}

#[test]
fn overlay_passes_clicks_through_and_input_click_hits_target() {
    let _guard = lock_x11();
    let Some((conn, screen_num)) = x11_available() else {
        return;
    };
    let root = conn.setup().roots[screen_num].root;
    let target = create_test_window(&conn, root, 40, 40, 160, 100, EventMask::BUTTON_PRESS);
    set_active_window(&conn, root, target);
    thread::sleep(Duration::from_millis(50));
    drain_events(&conn);

    let x = X11::connect().expect("X11 + extensions + hotkey grab");
    let overlay = Overlay::new(&x).expect("ARGB click-through overlay");

    let attrs = conn
        .get_window_attributes(overlay.window())
        .unwrap()
        .reply()
        .unwrap();
    assert!(attrs.override_redirect);
    let geom = conn
        .get_geometry(overlay.window())
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(geom.depth, 32);

    let info = x.window_info(target).unwrap();
    let (click_x, click_y) = info.geometry.center();
    overlay
        .draw(
            &[Label {
                number: 7,
                rect: info.geometry,
                target: Target::Point,
            }],
            Some("Test notice"),
        )
        .unwrap();

    Input::new(&x).click(click_x, click_y, 1).unwrap();

    let deadline = Instant::now() + Duration::from_secs(1);
    let mut saw_target = false;
    while Instant::now() < deadline {
        if let Some(Event::ButtonPress(e)) = conn.poll_for_event().unwrap()
            && e.event == target
            && e.detail == 1
        {
            saw_target = true;
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        saw_target,
        "click through overlay should arrive at target window"
    );

    assert!(
        overlay
            .handle_event(&Event::Expose(ExposeEvent {
                response_type: EXPOSE_EVENT,
                sequence: 0,
                window: overlay.window(),
                x: 0,
                y: 0,
                width: 100,
                height: 100,
                count: 0,
            }))
            .unwrap()
    );
    overlay.clear().unwrap();
    let _ = conn.destroy_window(target);
}

#[test]
fn hotkey_grab_reports_error_when_taken() {
    let _guard = lock_x11();
    if x11_available().is_none() {
        return;
    }
    let _first = X11::connect().expect("first Super+Space grab should succeed");
    let err = match X11::connect() {
        Ok(_) => panic!("second Super+Space grab should fail with HotkeyTaken"),
        Err(e) => e,
    };
    assert!(
        matches!(err, X11Error::HotkeyTaken),
        "expected HotkeyTaken, got {err}"
    );
    assert!(err.to_string().contains("Super+Space"));
}

#[test]
fn window_info_applies_gtk_frame_extents_and_lists_monitors() {
    let _guard = lock_x11();
    let Some((conn, screen_num)) = x11_available() else {
        return;
    };
    let root = conn.setup().roots[screen_num].root;
    let win = create_test_window(&conn, root, 100, 120, 400, 300, EventMask::NO_EVENT);

    let wm_class = conn
        .intern_atom(false, b"WM_CLASS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        wm_class,
        AtomEnum::STRING,
        b"dilo\0DiloTest\0",
    )
    .unwrap()
    .check()
    .unwrap();

    let extents_atom = conn
        .intern_atom(false, b"_GTK_FRAME_EXTENTS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        extents_atom,
        AtomEnum::CARDINAL,
        &[10, 12, 20, 14],
    )
    .unwrap()
    .check()
    .unwrap();
    conn.flush().unwrap();

    let x = X11::connect().expect("X11 connect");
    let info = x.window_info(win).unwrap();
    assert_eq!(info.class, "DiloTest");

    let raw_pos = conn
        .translate_coordinates(win, root, 0, 0)
        .unwrap()
        .reply()
        .unwrap();
    let raw_geom = conn.get_geometry(win).unwrap().reply().unwrap();
    assert_eq!(info.geometry.x, raw_pos.dst_x as i32 + 10);
    assert_eq!(info.geometry.y, raw_pos.dst_y as i32 + 20);
    assert_eq!(info.geometry.width, raw_geom.width as u32 - 22);
    assert_eq!(info.geometry.height, raw_geom.height as u32 - 34);

    let monitors = x.monitors().unwrap();
    assert!(!monitors.is_empty());
    assert!(monitors[0].geometry.width > 0 && monitors[0].geometry.height > 0);
    let _ = conn.destroy_window(win);
}

#[test]
fn unicode_spanish_and_linebreaks_with_us_and_latam_layouts() {
    let _guard = lock_x11();
    let Some((conn, screen_num)) = x11_available() else {
        return;
    };
    let root = conn.setup().roots[screen_num].root;
    let target = create_test_window(&conn, root, 10, 10, 500, 120, EventMask::KEY_PRESS);
    set_active_window(&conn, root, target);
    thread::sleep(Duration::from_millis(50));

    let spanish_200 = concat!(
        "¡Hola! ¿Cómo estás hoy? El niño pequeño comió piñón, azúcar y café ",
        "caliente mientras veía el pingüino en la montaña. Mañana iremos a la ",
        "reunión rápida con más información útil para todos en el país. ¡Éxito!"
    );
    assert!(spanish_200.chars().count() >= 200);

    for layout in ["us", "latam"] {
        let status = Command::new("setxkbmap")
            .args(["-layout", layout])
            .status()
            .expect("setxkbmap should be installed");
        assert!(status.success(), "setxkbmap -layout {layout} failed");
        thread::sleep(Duration::from_millis(50));
        drain_events(&conn);

        let before_map = snapshot_keymap(&conn);
        let x = X11::connect().expect("X11 connect");
        {
            let input = Input::new(&x);
            let generation = Generation::default();

            let sample = "ñ á é í ó ú ü ¿ ¡";
            assert!(input.type_text(sample, &generation, 0, target).unwrap());
            let (got, saw_return) = decode_typed_keys(&conn, Duration::from_millis(80));
            assert!(!saw_return, "layout {layout}: sample emitted Return");
            assert_eq!(got, sample, "layout {layout}: Spanish characters mismatch");

            drain_events(&conn);
            assert!(
                input
                    .type_text(spanish_200, &generation, 0, target)
                    .unwrap()
            );
            let (got_long, saw_return) = decode_typed_keys(&conn, Duration::from_millis(120));
            assert!(!saw_return, "layout {layout}: long text emitted Return");
            assert_eq!(
                got_long, spanish_200,
                "layout {layout}: 200-char Spanish text mismatch"
            );

            drain_events(&conn);
            let with_breaks = "hola\nmundo\r\nfin\u{2028}ok";
            assert!(
                input
                    .type_text(with_breaks, &generation, 0, target)
                    .unwrap()
            );
            let (got_breaks, saw_return) = decode_typed_keys(&conn, Duration::from_millis(80));
            assert!(
                !saw_return,
                "layout {layout}: line break must never emit Return"
            );
            assert!(!got_breaks.contains('\n') && !got_breaks.contains('\r'));
            assert_eq!(got_breaks, "hola mundo  fin ok");
        }
        thread::sleep(Duration::from_millis(20));
        let after_map = snapshot_keymap(&conn);
        assert_eq!(
            after_map, before_map,
            "layout {layout}: keyboard map was not restored on Input drop"
        );
    }
    let _ = conn.destroy_window(target);
}

#[test]
fn cancellation_stops_typing_within_100ms() {
    let _guard = lock_x11();
    let Some((conn, screen_num)) = x11_available() else {
        return;
    };
    let root = conn.setup().roots[screen_num].root;
    let target = create_test_window(&conn, root, 10, 10, 400, 100, EventMask::KEY_PRESS);
    set_active_window(&conn, root, target);
    thread::sleep(Duration::from_millis(50));

    let generation = Generation::default();
    let expected = generation.current();
    let gen_clone = generation.clone();

    let handle = thread::spawn(move || {
        let x = X11::connect().expect("X11 connect in worker");
        let input = Input::new(&x);
        input
            .type_text(&"texto ".repeat(500), &gen_clone, expected, target)
            .unwrap()
    });

    thread::sleep(Duration::from_millis(20));
    let cancelled_at = Instant::now();
    generation.cancel();
    let finished = handle.join().unwrap();
    let stop_delay = cancelled_at.elapsed();

    assert!(!finished, "cancelled typing must return false");
    assert!(
        stop_delay < Duration::from_millis(100),
        "cancellation took {stop_delay:?}, expected < 100ms"
    );
    let _ = conn.destroy_window(target);
}

#[test]
fn focus_change_stops_typing() {
    let _guard = lock_x11();
    let Some((conn, screen_num)) = x11_available() else {
        return;
    };
    let root = conn.setup().roots[screen_num].root;
    let target_a = create_test_window(&conn, root, 10, 10, 300, 100, EventMask::KEY_PRESS);
    let target_b = create_test_window(&conn, root, 320, 10, 300, 100, EventMask::KEY_PRESS);
    set_active_window(&conn, root, target_a);
    thread::sleep(Duration::from_millis(50));

    let generation = Generation::default();
    let expected = generation.current();
    let gen_clone = generation.clone();

    let handle = thread::spawn(move || {
        let x = X11::connect().expect("X11 connect in worker");
        let input = Input::new(&x);
        input
            .type_text(&"texto ".repeat(500), &gen_clone, expected, target_a)
            .unwrap()
    });

    thread::sleep(Duration::from_millis(20));
    set_active_window(&conn, root, target_b);
    let finished = handle.join().unwrap();
    assert!(!finished, "focus change must stop typing");

    let _ = conn.destroy_window(target_a);
    let _ = conn.destroy_window(target_b);
}
