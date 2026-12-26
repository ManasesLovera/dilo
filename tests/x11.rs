//! X11 acceptance tests. Each test starts its own private Xvfb display with xfwm4 and
//! never connects to an ambient display. Skips cleanly when Xvfb, xfwm4 or setxkbmap
//! is unavailable.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::process::ExitStatusExt,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Mutex, MutexGuard, mpsc},
    thread,
    time::{Duration, Instant},
};

use dilo::{
    core::Generation,
    labels::{Label, Rect, Target},
    x11::{X11, X11Error, input::Input, overlay::Overlay},
};
use x11rb::{
    COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME,
    connection::Connection as _,
    protocol::{Event, xproto::*, xtest::ConnectionExt as _},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};
use xkeysym::Keysym;

const X_TEST_KEY_PRESS: u8 = 2;
const X_TEST_KEY_RELEASE: u8 = 3;
const KEYSYM_SPACE: u32 = 0x0020;
const KEYSYM_SUPER_L: u32 = 0xffeb;
const KEYSYM_SUPER_R: u32 = 0xffec;
const KEYSYM_NUM_LOCK: u32 = 0xff7f;
const KEYSYM_CAPS_LOCK: u32 = 0xffe5;

// Serialize tests so at most one private Xvfb and xfwm4 pair runs at a time.
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_tests() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

struct TestDisplay {
    name: String,
    xvfb: Child,
    xfwm4: Option<Child>,
}

impl TestDisplay {
    fn start() -> Option<Self> {
        let mut xvfb = match Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "1920x1080x24",
                "-nolisten",
                "tcp",
            ])
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping X11 test: cannot start Xvfb ({err})");
                return None;
            }
            Err(err) => panic!("cannot start Xvfb: {err}"),
        };
        let Some(stdout) = xvfb.stdout.take() else {
            let _ = xvfb.kill();
            let _ = xvfb.wait();
            eprintln!("skipping X11 test: Xvfb has no stdout pipe");
            return None;
        };
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line);
            let _ = tx.send(result.map(|_| line));
        });
        let display_number = match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(line)) => line.trim().to_owned(),
            Ok(Err(err)) => {
                stop_child(&mut xvfb);
                panic!("cannot read Xvfb display number: {err}");
            }
            Err(_) => {
                stop_child(&mut xvfb);
                panic!("Xvfb did not report a display number within 30s");
            }
        };
        if display_number.is_empty() {
            stop_child(&mut xvfb);
            panic!("Xvfb reported an empty display number");
        }
        let name = format!(":{display_number}");

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match RustConnection::connect(Some(&name)) {
                Ok(_) => break,
                Err(err) if Instant::now() >= deadline => {
                    stop_child(&mut xvfb);
                    panic!("Xvfb display {name} is not ready: {err}");
                }
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }

        let xfwm4 = match Command::new("xfwm4")
            .args(["--compositor=off"])
            .env("DISPLAY", &name)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("SESSION_MANAGER")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping X11 test: cannot start xfwm4 ({err})");
                stop_child(&mut xvfb);
                return None;
            }
            Err(err) => {
                stop_child(&mut xvfb);
                panic!("cannot start xfwm4: {err}");
            }
        };
        let display = Self {
            name,
            xvfb,
            xfwm4: Some(xfwm4),
        };
        if !display.wait_for_window_manager() {
            panic!("xfwm4 did not become ready within 30s");
        }
        Some(display)
    }

    fn wait_for_window_manager(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok((conn, screen_num)) = RustConnection::connect(Some(&self.name)) {
                let root = conn.setup().roots[screen_num].root;
                if let Ok(atom_cookie) = conn.intern_atom(false, b"_NET_SUPPORTING_WM_CHECK")
                    && let Ok(atom_reply) = atom_cookie.reply()
                    && let Ok(cookie) =
                        conn.get_property(false, root, atom_reply.atom, AtomEnum::WINDOW, 0, 1)
                    && let Ok(reply) = cookie.reply()
                    && reply
                        .value32()
                        .and_then(|mut values| values.next())
                        .is_some()
                {
                    return true;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn connect(&self) -> (RustConnection, usize) {
        RustConnection::connect(Some(&self.name)).expect("connect to private Xvfb")
    }
}

impl Drop for TestDisplay {
    fn drop(&mut self) {
        if let Some(mut wm) = self.xfwm4.take() {
            stop_child(&mut wm);
        }
        stop_child(&mut self.xvfb);
    }
}

fn stop_child(child: &mut Child) {
    let pid = child.id();
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();
    if wait_for_exit(child, Duration::from_secs(2)).is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn private_display() -> Option<(MutexGuard<'static, ()>, TestDisplay)> {
    let guard = lock_tests();
    TestDisplay::start().map(|display| (guard, display))
}

fn set_layout(display: &str, layout: &str) -> bool {
    match Command::new("setxkbmap")
        .args(["-layout", layout])
        .env("DISPLAY", display)
        .env_remove("WAYLAND_DISPLAY")
        .status()
    {
        Ok(status) if status.success() => true,
        Ok(status) => panic!("setxkbmap -layout {layout} failed ({status})"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping X11 layout test: cannot run setxkbmap ({err})");
            false
        }
        Err(err) => panic!("cannot run setxkbmap: {err}"),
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

fn set_input_focus_only(conn: &RustConnection, focus: Window) {
    conn.set_input_focus(InputFocus::PARENT, focus, CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
}

fn set_active_property_only(conn: &RustConnection, root: Window, target: Window) {
    let atom = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property32(PropMode::REPLACE, root, atom, AtomEnum::WINDOW, &[target])
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
}

fn active_window_property(conn: &RustConnection, root: Window) -> Option<Window> {
    let atom = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let reply = conn
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
        .unwrap()
        .reply()
        .unwrap();
    reply.value32().and_then(|mut values| values.next())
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
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(event_mask),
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

fn find_keycode(conn: &RustConnection, keysym: u32) -> Option<u8> {
    let setup = conn.setup();
    let count = setup.max_keycode - setup.min_keycode + 1;
    let reply = conn
        .get_keyboard_mapping(setup.min_keycode, count)
        .unwrap()
        .reply()
        .unwrap();
    let per = reply.keysyms_per_keycode as usize;
    (setup.min_keycode..=setup.max_keycode).find(|&keycode| {
        let start = (keycode - setup.min_keycode) as usize * per;
        reply.keysyms[start..start + per].contains(&keysym)
    })
}

fn modifier_mask_for_keysym(conn: &RustConnection, keysym: u32) -> Option<u16> {
    let mods = conn.get_modifier_mapping().unwrap().reply().unwrap();
    let per_mod = mods.keycodes_per_modifier() as usize;
    if per_mod == 0 {
        return None;
    }
    let setup = conn.setup();
    let count = setup.max_keycode - setup.min_keycode + 1;
    let map = conn
        .get_keyboard_mapping(setup.min_keycode, count)
        .unwrap()
        .reply()
        .unwrap();
    let per = map.keysyms_per_keycode as usize;
    for (idx, &keycode) in mods.keycodes.iter().enumerate() {
        if keycode == 0 {
            continue;
        }
        let start = (keycode - setup.min_keycode) as usize * per;
        if map.keysyms[start..start + per].contains(&keysym) {
            return Some(1u16 << (idx / per_mod));
        }
    }
    None
}

fn probe_key_state(conn: &RustConnection, root: Window, probe: Window, keycode: u8) -> u16 {
    drain_events(conn);
    conn.xtest_fake_input(X_TEST_KEY_PRESS, keycode, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    conn.xtest_fake_input(X_TEST_KEY_RELEASE, keycode, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(Event::KeyPress(event)) = conn.poll_for_event().unwrap()
            && event.event == probe
        {
            return u16::from(event.state);
        }
        assert!(Instant::now() < deadline, "probe KeyPress did not arrive");
        thread::sleep(Duration::from_millis(2));
    }
}

fn press_keycode(conn: &RustConnection, root: Window, keycode: u8) {
    conn.xtest_fake_input(X_TEST_KEY_PRESS, keycode, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    conn.xtest_fake_input(X_TEST_KEY_RELEASE, keycode, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
    let _ = conn.get_input_focus().unwrap().reply().unwrap();
}

fn wait_hotkey_event(x: &X11) -> Event {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(event) = x.poll_event().unwrap()
            && matches!(event, Event::KeyPress(_))
        {
            return event;
        }
        assert!(
            Instant::now() < deadline,
            "Super+Space did not arrive through the grab"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn overlay_passes_clicks_through_and_input_click_hits_target() {
    let Some((_guard, display)) = private_display() else {
        return;
    };
    let (conn, screen_num) = display.connect();
    let root = conn.setup().roots[screen_num].root;
    let target = create_test_window(&conn, root, 40, 40, 160, 100, EventMask::BUTTON_PRESS);
    set_active_window(&conn, root, target);
    thread::sleep(Duration::from_millis(50));
    drain_events(&conn);

    let x = X11::connect_display(Some(&display.name)).expect("X11 + extensions + hotkey grab");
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
fn overlay_draws_labels_and_typed_box_immediately_without_compositor() {
    let Some((_guard, display)) = private_display() else {
        return;
    };
    let (conn, screen_num) = display.connect();
    let root = conn.setup().roots[screen_num].root;
    let screen = &conn.setup().roots[screen_num];
    let backdrop = conn.generate_id().unwrap();
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        backdrop,
        root,
        0,
        0,
        screen.width_in_pixels,
        screen.height_in_pixels,
        0,
        WindowClass::INPUT_OUTPUT,
        COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0x20_40_80),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(backdrop).unwrap().check().unwrap();
    conn.flush().unwrap();
    thread::sleep(Duration::from_millis(50));

    let x = X11::connect_display(Some(&display.name)).expect("X11 connect");
    let overlay = Overlay::new(&x).expect("ARGB overlay");

    let capture = |x: i16, y: i16, width: u16, height: u16| -> Vec<[u8; 3]> {
        let reply = conn
            .get_image(ImageFormat::Z_PIXMAP, root, x, y, width, height, u32::MAX)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(
            reply.data.len(),
            usize::from(width) * usize::from(height) * 4
        );
        reply
            .data
            .chunks_exact(4)
            .map(|pixel| [pixel[2], pixel[1], pixel[0]])
            .collect()
    };

    let label_rect = Rect {
        x: 200,
        y: 180,
        width: 120,
        height: 80,
    };
    overlay
        .draw(
            &[Label {
                number: 7,
                rect: label_rect,
                target: Target::Point,
            }],
            None,
        )
        .unwrap();
    // No Expose or other event is handled between draw() and this capture.
    let label_pixels = capture(190, 170, 46, 46);
    let white = label_pixels
        .iter()
        .filter(|pixel| pixel.iter().all(|channel| *channel >= 200))
        .count();
    assert!(
        white >= 10,
        "label digit was not visible right after draw(): {white} white pixels"
    );

    overlay.draw_box("hola").unwrap();
    let box_pixels = capture(680, 28, 560, 46);
    let box_white = box_pixels
        .iter()
        .filter(|pixel| pixel.iter().all(|channel| *channel >= 200))
        .count();
    assert!(
        box_white >= 20,
        "typed box text was not visible right after draw_box(): {box_white} white pixels"
    );
    let old_label_pixels = capture(198, 178, 30, 30);
    let black = old_label_pixels
        .iter()
        .filter(|pixel| pixel.iter().all(|channel| *channel < 20))
        .count();
    assert_eq!(
        black, 0,
        "draw_box kept the old label shape, leaving black pixels without a compositor"
    );
    let _ = conn.destroy_window(backdrop);
}

#[test]
fn hotkey_grab_reports_error_when_taken() {
    let Some((_guard, display)) = private_display() else {
        return;
    };
    let _first =
        X11::connect_display(Some(&display.name)).expect("first Super+Space grab should succeed");
    let err = match X11::connect_display(Some(&display.name)) {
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
fn hotkey_grab_works_with_numlock_and_capslock() {
    let Some((_guard, display)) = private_display() else {
        return;
    };
    let (conn, screen_num) = display.connect();
    let root = conn.setup().roots[screen_num].root;

    let space = find_keycode(&conn, KEYSYM_SPACE).expect("Space keycode");
    let super_key = find_keycode(&conn, KEYSYM_SUPER_L)
        .or_else(|| find_keycode(&conn, KEYSYM_SUPER_R))
        .expect("Super keycode");
    let num_lock = find_keycode(&conn, KEYSYM_NUM_LOCK).expect("Num_Lock keycode");
    let caps_lock = find_keycode(&conn, KEYSYM_CAPS_LOCK).expect("Caps_Lock keycode");
    let caps_mask = modifier_mask_for_keysym(&conn, KEYSYM_CAPS_LOCK).expect("CapsLock modifier");
    let num_mask = modifier_mask_for_keysym(&conn, KEYSYM_NUM_LOCK).expect("NumLock modifier");
    let lock_masks = caps_mask | num_mask;

    let probe = create_test_window(&conn, root, 10, 10, 200, 100, EventMask::KEY_PRESS);
    set_active_window(&conn, root, probe);
    thread::sleep(Duration::from_millis(50));
    drain_events(&conn);

    let initial = probe_key_state(&conn, root, probe, space);
    if initial & caps_mask != 0 {
        press_keycode(&conn, root, caps_lock);
    }
    if initial & num_mask != 0 {
        press_keycode(&conn, root, num_lock);
    }
    let off = probe_key_state(&conn, root, probe, space);
    assert_eq!(off & lock_masks, 0, "CapsLock and NumLock should start off");

    let x = X11::connect_display(Some(&display.name)).expect("X11 connect");
    let check_hotkey = |expected_locks: u16| {
        conn.xtest_fake_input(X_TEST_KEY_PRESS, super_key, 0, root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        conn.xtest_fake_input(X_TEST_KEY_PRESS, space, 0, root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        conn.flush().unwrap();

        let event = wait_hotkey_event(&x);
        assert!(
            x.is_hotkey(&event),
            "Super+Space should be recognized with locks {expected_locks:#x}"
        );
        if let Event::KeyPress(key) = event {
            assert_eq!(
                u16::from(key.state) & lock_masks,
                expected_locks & lock_masks,
                "KeyPress state should report the active lock keys"
            );
        }

        conn.xtest_fake_input(X_TEST_KEY_RELEASE, space, 0, root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        conn.xtest_fake_input(X_TEST_KEY_RELEASE, super_key, 0, root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        conn.flush().unwrap();
        thread::sleep(Duration::from_millis(10));
    };

    check_hotkey(0);

    press_keycode(&conn, root, caps_lock);
    assert_eq!(
        probe_key_state(&conn, root, probe, space) & lock_masks,
        caps_mask,
        "CapsLock should be on"
    );
    check_hotkey(caps_mask);

    press_keycode(&conn, root, num_lock);
    assert_eq!(
        probe_key_state(&conn, root, probe, space) & lock_masks,
        caps_mask | num_mask,
        "CapsLock and NumLock should both be on"
    );
    check_hotkey(caps_mask | num_mask);

    press_keycode(&conn, root, caps_lock);
    assert_eq!(
        probe_key_state(&conn, root, probe, space) & lock_masks,
        num_mask,
        "only NumLock should be on"
    );
    check_hotkey(num_mask);

    press_keycode(&conn, root, num_lock);
    assert_eq!(
        probe_key_state(&conn, root, probe, space) & lock_masks,
        0,
        "CapsLock and NumLock should be off again"
    );
    check_hotkey(0);

    let _ = conn.destroy_window(probe);
}

#[test]
fn window_info_applies_gtk_frame_extents_and_lists_monitors() {
    let Some((_guard, display)) = private_display() else {
        return;
    };
    let (conn, screen_num) = display.connect();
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

    let x = X11::connect_display(Some(&display.name)).expect("X11 connect");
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
    let Some((_guard, display)) = private_display() else {
        return;
    };
    let (conn, screen_num) = display.connect();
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
        if !set_layout(&display.name, layout) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
        drain_events(&conn);

        let before_map = snapshot_keymap(&conn);
        let x = X11::connect_display(Some(&display.name)).expect("X11 connect");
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
    let Some((_guard, display)) = private_display() else {
        return;
    };
    let (conn, screen_num) = display.connect();
    let root = conn.setup().roots[screen_num].root;
    let target = create_test_window(&conn, root, 10, 10, 400, 100, EventMask::KEY_PRESS);
    set_active_window(&conn, root, target);
    thread::sleep(Duration::from_millis(50));

    let generation = Generation::default();
    let expected = generation.current();
    let gen_clone = generation.clone();
    let display_name = display.name.clone();

    let handle = thread::spawn(move || {
        let x = X11::connect_display(Some(&display_name)).expect("X11 connect in worker");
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
    let Some((_guard, display)) = private_display() else {
        return;
    };
    let (conn, screen_num) = display.connect();
    let root = conn.setup().roots[screen_num].root;
    let target_a = create_test_window(&conn, root, 10, 10, 300, 100, EventMask::KEY_PRESS);
    let target_b = create_test_window(&conn, root, 320, 10, 300, 100, EventMask::KEY_PRESS);
    set_active_window(&conn, root, target_a);
    thread::sleep(Duration::from_millis(50));

    let generation = Generation::default();
    let expected = generation.current();
    let gen_clone = generation.clone();
    let display_name = display.name.clone();

    let handle = thread::spawn(move || {
        let x = X11::connect_display(Some(&display_name)).expect("X11 connect in worker");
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

#[test]
fn focus_moved_to_none_root_pointer_root_or_another_window_stops_typing() {
    let Some((_guard, display)) = private_display() else {
        return;
    };
    let (conn, screen_num) = display.connect();
    let root = conn.setup().roots[screen_num].root;
    let target = create_test_window(&conn, root, 10, 10, 400, 100, EventMask::KEY_PRESS);
    let other = create_test_window(&conn, root, 420, 10, 400, 100, EventMask::KEY_PRESS);

    for focus in [0, 1, root, other] {
        set_active_window(&conn, root, target);
        thread::sleep(Duration::from_millis(60));
        // Move the X input focus away, then put the active-window property back on
        // the old window to model a WM whose property has not caught up yet.
        set_input_focus_only(&conn, focus);
        thread::sleep(Duration::from_millis(30));
        set_active_property_only(&conn, root, target);
        assert_eq!(active_window_property(&conn, root), Some(target));

        let x = X11::connect_display(Some(&display.name)).expect("X11 connect");
        let input = Input::new(&x);
        let generation = Generation::default();
        assert!(
            !input
                .type_text("hola mundo", &generation, 0, target)
                .unwrap(),
            "focus {focus} must stop typing even while _NET_ACTIVE_WINDOW still names the target"
        );
        assert_eq!(
            active_window_property(&conn, root),
            Some(target),
            "the active property must remain on the old window for this test"
        );
    }
    let _ = conn.destroy_window(target);
    let _ = conn.destroy_window(other);
}

#[test]
fn sigterm_restores_temporary_keyboard_map() {
    let Some((_guard, display)) = private_display() else {
        return;
    };
    if !set_layout(&display.name, "us") {
        return;
    }
    let (conn, _screen_num) = display.connect();
    thread::sleep(Duration::from_millis(50));
    drain_events(&conn);
    let before = snapshot_keymap(&conn);

    let exe = std::env::current_exe().expect("test executable path");
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "sigterm_restore_helper_process",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("DISPLAY", &display.name)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("DILO_X11_SIGTERM_HELPER", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn helper test process");
    let stdout = child.stdout.take().expect("helper stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let ready_deadline = Instant::now() + Duration::from_secs(10);
    let ready = loop {
        let remaining = ready_deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(line) if line.contains("DILO_READY_FOR_SIGTERM") => break true,
            Ok(_) => {}
            Err(_) => break false,
        }
    };
    if !ready {
        let _ = child.kill();
        let _ = child.wait();
        panic!("helper process did not become ready");
    }

    let pid = child.id();
    let killed = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("run kill -TERM");
    assert!(killed.success(), "kill -TERM failed for helper {pid}");
    let Some(status) = wait_for_exit(&mut child, Duration::from_secs(5)) else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("helper process did not exit after SIGTERM");
    };
    assert_eq!(
        status.signal(),
        Some(15),
        "helper should terminate by SIGTERM, got {status:?}"
    );

    thread::sleep(Duration::from_millis(100));
    let after = snapshot_keymap(&conn);
    assert_eq!(after, before, "keyboard map was not restored on SIGTERM");
}

#[test]
#[ignore]
fn sigterm_restore_helper_process() {
    if std::env::var_os("DILO_X11_SIGTERM_HELPER").is_none() {
        eprintln!("helper test only runs as a child of sigterm_restores_temporary_keyboard_map");
        return;
    }
    let display = std::env::var("DISPLAY").expect("DISPLAY set by parent");
    let (conn, screen_num) = RustConnection::connect(Some(&display)).expect("helper X11 connect");
    let root = conn.setup().roots[screen_num].root;
    let target = create_test_window(&conn, root, 10, 10, 400, 100, EventMask::KEY_PRESS);
    set_active_window(&conn, root, target);
    thread::sleep(Duration::from_millis(50));
    let x = X11::connect_display(Some(&display)).expect("helper X11");
    let input = Input::new(&x);
    let generation = Generation::default();
    assert!(
        input
            .type_text("ñáéíóúü¿¡", &generation, 0, target)
            .unwrap()
    );
    println!("DILO_READY_FOR_SIGTERM");
    std::io::stdout().flush().expect("flush stdout");
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}
