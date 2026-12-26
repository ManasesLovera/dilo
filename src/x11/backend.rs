//! The X11 implementation of the desktop interface; see [`crate::backend`].

use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use x11rb::{
    CURRENT_TIME,
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GrabMode, GrabStatus, Window,
        },
    },
};

use super::{
    Result, X11, active_window,
    input::{Input as X11Input, defer_signal_exit},
    overlay::Overlay,
    widget::{FloatingLogo, WidgetClick},
};
use crate::{
    backend::{Events, Link, TabKeys, chord_names, tab_keys},
    command::Tab,
    config::Config,
    core::Generation,
    labels::Label,
    messages::{ActiveWindowInfo, DesktopEvent, DesktopRequest, Input, Notice, Spoken},
    metrics::CommandId,
    typed::{self, KeyLayout},
};

struct X11Ui {
    active_window: Window,
    active_class: String,
    last_labels: Vec<Label>,
    last_notice: Option<Notice>,
    box_open: bool,
    box_text: String,
    box_grab_time: u32,
    layout: Option<KeyLayout>,
}

/// Runs the X11 thread until the request channel closes or the display is lost.
pub(crate) fn run(link: Link) {
    // The runtime handles SIGINT/SIGTERM and restores the keyboard map when this
    // thread drops its Input.
    defer_signal_exit();
    let Link {
        requests,
        events,
        generation,
        config,
        ready,
    } = link;
    let x = match X11::connect() {
        Ok(x) => x,
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };
    let overlay = match Overlay::new(&x) {
        Ok(overlay) => overlay,
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };
    let widget = if config.floating_logo {
        match FloatingLogo::new(&x, config.floating_logo_scale, config.primary_language) {
            Ok(widget) => Some(widget),
            Err(error) => {
                let _ = ready.send(Err(error.to_string()));
                return;
            }
        }
    } else {
        None
    };
    let input = X11Input::new(&x);
    let active_atom = match x.conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") {
        Ok(cookie) => match cookie.reply() {
            Ok(reply) => reply.atom,
            Err(error) => {
                let _ = ready.send(Err(format!("X11 atom: {error}")));
                return;
            }
        },
        Err(error) => {
            let _ = ready.send(Err(format!("X11 atom: {error}")));
            return;
        }
    };
    let root_events = x.conn.change_window_attributes(
        x.root,
        &ChangeWindowAttributesAux::new()
            .event_mask(EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY),
    );
    let root_events = match root_events {
        Ok(cookie) => cookie.check().map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = root_events {
        let _ = ready.send(Err(format!("X11 root events: {error}")));
        return;
    }

    let mut ui = X11Ui {
        active_window: x.root,
        active_class: String::new(),
        last_labels: Vec::new(),
        last_notice: None,
        box_open: false,
        box_text: String::new(),
        box_grab_time: 0,
        layout: None,
    };
    refresh_active(&x, &mut ui, &events, false);
    let _ = ready.send(Ok(()));

    // Wake every millisecond while handling input, then back off to 10 ms when idle
    // so the polling loop does not spend measurable CPU during silence.
    let mut idle = 0u32;
    loop {
        let mut worked = false;
        loop {
            match requests.try_recv() {
                Ok(request) => {
                    worked = true;
                    handle_x11_request(
                        &x,
                        &overlay,
                        widget.as_ref(),
                        &input,
                        &config,
                        &mut ui,
                        request,
                        &generation,
                        &events,
                    );
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        loop {
            match x.poll_event() {
                Ok(Some(event)) => {
                    worked = true;
                    let _ = handle_x11_event(
                        &x,
                        &overlay,
                        widget.as_ref(),
                        &mut ui,
                        event,
                        active_atom,
                        &events,
                    );
                }
                Ok(None) => break,
                Err(_) => {
                    events.quit();
                    return;
                }
            }
        }
        if worked {
            idle = 0;
            thread::sleep(Duration::from_millis(1));
        } else if idle < 4 {
            idle += 1;
            thread::sleep(Duration::from_millis(1));
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn window_context(x: &X11) -> (ActiveWindowInfo, Window) {
    let id = active_window(&x.conn, x.root).unwrap_or(x.root);
    if id != x.root
        && let Ok(info) = x.window_info(id)
    {
        let pid = x.window_pid(id).ok().flatten().unwrap_or(0);
        return (
            ActiveWindowInfo {
                pid,
                class: info.class,
                geometry: info.geometry,
                window: u64::from(id),
                surface: None,
            },
            id,
        );
    }
    let geometry = x
        .monitors()
        .ok()
        .and_then(|monitors| {
            monitors
                .iter()
                .find(|monitor| monitor.primary)
                .or_else(|| monitors.first())
                .map(|monitor| monitor.geometry)
        })
        .or_else(|| x.root_geometry().ok())
        .unwrap_or_default();
    (
        ActiveWindowInfo {
            pid: 0,
            class: String::new(),
            geometry,
            window: u64::from(x.root),
            surface: None,
        },
        x.root,
    )
}

fn refresh_active(x: &X11, ui: &mut X11Ui, events: &Events, notify: bool) {
    let (info, id) = window_context(x);
    if id != x.root
        && let Ok(cookie) = x.conn.change_window_attributes(
            id,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::BUTTON_PRESS),
        )
    {
        let _ = cookie.check();
    }
    if id != ui.active_window || info.class != ui.active_class {
        ui.active_window = id;
        ui.active_class = info.class.clone();
    }
    events.send(DesktopEvent::ActiveWindow(info));
    if notify {
        events.send(DesktopEvent::WindowChanged);
    }
}

fn load_layout(x: &X11) -> Option<KeyLayout> {
    let setup = x.conn.setup();
    let count = setup.max_keycode - setup.min_keycode + 1;
    let reply = x
        .conn
        .get_keyboard_mapping(setup.min_keycode, count)
        .ok()?
        .reply()
        .ok()?;
    Some(KeyLayout::new(
        setup.min_keycode,
        reply.keysyms_per_keycode,
        reply.keysyms,
    ))
}

fn open_box(x: &X11, overlay: &Overlay, ui: &mut X11Ui, time: u32) -> bool {
    let grab = |time: u32| {
        x.conn
            .grab_keyboard(false, x.root, time, GrabMode::ASYNC, GrabMode::ASYNC)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.status == GrabStatus::SUCCESS)
    };
    // A real timestamp lets the matching ungrab succeed later. CurrentTime is
    // only a fallback, but then the server records its own grab time.
    let mut grab_time = time;
    let mut grabbed = grab(time);
    if !grabbed && time != CURRENT_TIME {
        grab_time = CURRENT_TIME;
        grabbed = grab(CURRENT_TIME);
    }
    if !grabbed {
        return false;
    }
    ui.box_grab_time = grab_time;
    ui.box_open = true;
    ui.box_text.clear();
    ui.layout = load_layout(x);
    let _ = overlay.raise();
    let _ = overlay.draw_box("");
    true
}

fn close_box(x: &X11, overlay: &Overlay, ui: &mut X11Ui, restore: bool, time: u32) {
    if ui.box_open {
        let ungrab_time = if time == CURRENT_TIME {
            ui.box_grab_time
        } else {
            time
        };
        let _ = x.conn.ungrab_keyboard(ungrab_time);
        let _ = x.conn.flush();
        ui.box_open = false;
        ui.box_text.clear();
        ui.box_grab_time = 0;
        ui.layout = None;
    }
    if restore && (!ui.last_labels.is_empty() || ui.last_notice.is_some()) {
        let _ = overlay.draw(&ui.last_labels, ui.last_notice.map(Notice::text));
    } else {
        let _ = overlay.clear();
        if !restore {
            ui.last_labels.clear();
            ui.last_notice = None;
        }
    }
}

fn overlay_has_content(ui: &X11Ui) -> bool {
    ui.box_open || !ui.last_labels.is_empty() || ui.last_notice.is_some()
}

/// Keeps the logo above apps and labels/the typed box above the logo.
fn restack(overlay: &Overlay, widget: Option<&FloatingLogo<'_>>, ui: &X11Ui) {
    if let Some(widget) = widget {
        let _ = widget.raise();
    }
    if overlay_has_content(ui) {
        let _ = overlay.raise();
    }
}

fn handle_x11_event(
    x: &X11,
    overlay: &Overlay,
    widget: Option<&FloatingLogo<'_>>,
    ui: &mut X11Ui,
    event: Event,
    active_atom: u32,
    events: &Events,
) -> Result<()> {
    match &event {
        Event::Expose(expose)
            if widget.is_some_and(|widget| expose.window == widget.window())
                && expose.count == 0 =>
        {
            if let Some(widget) = widget {
                let _ = widget.handle_event(&event);
            }
        }
        Event::Expose(expose) if expose.window == overlay.window() && expose.count == 0 => {
            let _ = overlay.handle_event(&event);
        }
        Event::ButtonPress(button)
            if widget.is_some_and(|widget| button.event == widget.window()) =>
        {
            if button.detail == 1
                && let Some(action) = widget.and_then(|widget| {
                    widget.click_at(i32::from(button.event_x), i32::from(button.event_y))
                })
            {
                let event = match action {
                    WidgetClick::Hotkey => DesktopEvent::Hotkey,
                    WidgetClick::Stop => DesktopEvent::Stop,
                };
                events.send(event);
            }
        }
        Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
            if let Some(widget) = widget {
                let _ = widget.reposition();
            }
            restack(overlay, widget, ui);
        }
        Event::KeyPress(key) => {
            if x.is_hotkey(&event) {
                // Super+Space toggles voice listening; the typed box opens with
                // `dilo box`.
                events.send(DesktopEvent::Hotkey);
                return Ok(());
            }
            if !ui.box_open {
                return Ok(());
            }
            if ui.layout.is_none() {
                ui.layout = load_layout(x);
            }
            let action = match &ui.layout {
                Some(layout) => layout.action(key.detail, u16::from(key.state)),
                None => typed::KeyAction::Ignore,
            };
            match action {
                typed::KeyAction::Enter => {
                    let text = std::mem::take(&mut ui.box_text);
                    close_box(x, overlay, ui, true, key.time);
                    restack(overlay, widget, ui);
                    if !text.trim().is_empty() {
                        events.send(DesktopEvent::Typed {
                            id: CommandId::next(),
                            text: Spoken(text),
                        });
                    }
                }
                typed::KeyAction::Escape => {
                    close_box(x, overlay, ui, false, key.time);
                    restack(overlay, widget, ui);
                    events.send(DesktopEvent::TypedBox { open: false });
                }
                action => {
                    if typed::apply(&mut ui.box_text, action) {
                        let _ = overlay.draw_box(&ui.box_text);
                    }
                }
            }
        }
        Event::PropertyNotify(property)
            if property.window == x.root && property.atom == active_atom =>
        {
            refresh_active(x, ui, events, true);
            restack(overlay, widget, ui);
        }
        Event::ConfigureNotify(configure) if configure.window == ui.active_window => {
            refresh_active(x, ui, events, true);
            restack(overlay, widget, ui);
        }
        Event::MapNotify(map)
            if map.event == x.root
                && widget.is_some_and(|widget| {
                    map.window != widget.window() && map.window != overlay.window()
                }) =>
        {
            restack(overlay, widget, ui);
        }
        Event::ButtonPress(button) if button.event == ui.active_window => {
            events.send(DesktopEvent::WindowChanged);
            restack(overlay, widget, ui);
        }
        Event::DestroyNotify(destroy) if destroy.window == ui.active_window => {
            refresh_active(x, ui, events, true);
            restack(overlay, widget, ui);
        }
        Event::MappingNotify(_) if ui.box_open => {
            ui.layout = load_layout(x);
        }
        _ => {}
    }
    Ok(())
}

enum PerformOutcome {
    Done,
    Cancelled,
    Failed(String),
    /// The active terminal runs herdr; the tab action belongs to herdr.
    UseHerdr(Tab),
    /// The terminal may run herdr, so the action was skipped with a notice.
    Notice(Notice),
}

/// Runs synthetic pointer input at a root position, temporarily clearing the
/// widget's input region when that position is over it so the app below gets it.
fn input_through_widget(
    widget: Option<&FloatingLogo<'_>>,
    x: i32,
    y: i32,
    action: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Some(widget) = widget.filter(|widget| widget.covers_screen_point(x, y)) else {
        return action();
    };
    if let Err(error) = widget.suspend_input() {
        let _ = widget.restore_input();
        return Err(error);
    }
    let performed = action();
    // XTEST queues pointer events asynchronously; keep the widget's input
    // region empty until the server has routed them to the app below.
    if performed.is_ok() {
        thread::sleep(Duration::from_millis(25));
    }
    let restored = widget.restore_input();
    match (performed, restored) {
        (Err(error), _) | (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn perform_input(
    input: &X11Input,
    config: &Config,
    ui: &X11Ui,
    widget: Option<&FloatingLogo<'_>>,
    active: &ActiveWindowInfo,
    generation: &Generation,
    request_generation: u64,
    action: &Input,
) -> PerformOutcome {
    let result = match action {
        Input::Click { x: px, y: py } => {
            input_through_widget(widget, *px, *py, || input.click(*px, *py, 1))
        }
        Input::Press(key) => input.command_key(*key),
        Input::Scroll(scroll) => match input.pointer_position() {
            Ok((x, y)) => input_through_widget(widget, x, y, || input.scroll(*scroll)),
            Err(error) => Err(error),
        },
        Input::Type(text) => {
            return match input.type_text(&text.0, generation, request_generation, ui.active_window)
            {
                Ok(true) => PerformOutcome::Done,
                Ok(false) => PerformOutcome::Cancelled,
                Err(error) => PerformOutcome::Failed(error.to_string()),
            };
        }
        Input::TypeInWindow { text, window } => {
            let expected = window
                .and_then(|window| u32::try_from(window).ok())
                .unwrap_or(ui.active_window);
            return match input.type_text(&text.0, generation, request_generation, expected) {
                Ok(true) => PerformOutcome::Done,
                Ok(false) => PerformOutcome::Cancelled,
                Err(error) => PerformOutcome::Failed(error.to_string()),
            };
        }
        Input::DeleteWord => {
            let chord = chord_names(&config.keys_for(&active.class).delete_word);
            let names: Vec<&str> = chord.iter().map(String::as_str).collect();
            input.chord(&names)
        }
        Input::Tab(tab) => {
            let chord = match tab_keys(config, active, *tab) {
                TabKeys::Chord(chord) => chord_names(&chord),
                TabKeys::UseHerdr => return PerformOutcome::UseHerdr(*tab),
                TabKeys::Notice(notice) => return PerformOutcome::Notice(notice),
            };
            let names: Vec<&str> = chord.iter().map(String::as_str).collect();
            input.chord(&names)
        }
    };
    match result {
        Ok(()) => PerformOutcome::Done,
        Err(error) => PerformOutcome::Failed(error.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_x11_request(
    x: &X11,
    overlay: &Overlay,
    widget: Option<&FloatingLogo<'_>>,
    input: &X11Input,
    config: &Config,
    ui: &mut X11Ui,
    request: DesktopRequest,
    generation: &Generation,
    events: &Events,
) {
    match request {
        DesktopRequest::ShowLabels {
            id,
            generation: request_generation,
            labels,
            notice,
        } => {
            if !generation.is_current(request_generation) {
                events.send(DesktopEvent::Cancelled { id });
                return;
            }
            let _ = overlay.raise();
            let drawn = overlay.draw(&labels, notice.map(Notice::text));
            if ui.box_open {
                let _ = overlay.draw_box(&ui.box_text);
            }
            if drawn.is_ok() {
                ui.last_labels = labels;
                ui.last_notice = notice;
                restack(overlay, widget, ui);
                events.send(DesktopEvent::Done {
                    id,
                    at: Instant::now(),
                });
            } else {
                events.send(DesktopEvent::Cancelled { id });
            }
        }
        DesktopRequest::HideLabels => {
            if ui.box_open {
                let time = ui.box_grab_time;
                close_box(x, overlay, ui, false, time);
            }
            ui.last_labels.clear();
            ui.last_notice = None;
            let _ = overlay.clear();
            restack(overlay, widget, ui);
        }
        DesktopRequest::OpenBox {
            id,
            generation: request_generation,
        } => {
            if !generation.is_current(request_generation) {
                events.send(DesktopEvent::Cancelled { id });
                return;
            }
            if ui.box_open || open_box(x, overlay, ui, CURRENT_TIME) {
                restack(overlay, widget, ui);
                events.send(DesktopEvent::Done {
                    id,
                    at: Instant::now(),
                });
            } else {
                events.send(DesktopEvent::Cancelled { id });
            }
        }
        DesktopRequest::Perform {
            id,
            generation: request_generation,
            // Input goes to whatever has focus now; typing checks its window below.
            window: _,
            input: action,
        } => {
            if !generation.is_current(request_generation) {
                events.send(DesktopEvent::Cancelled { id });
                return;
            }
            // Read the active window now, not from the last event, so herdr detection
            // and the key map belong to the window that has focus at this moment.
            let (active, _) = window_context(x);
            match perform_input(
                input,
                config,
                ui,
                widget,
                &active,
                generation,
                request_generation,
                &action,
            ) {
                PerformOutcome::Done => {
                    // Confirm the X server has processed the action before timing it.
                    if let Ok(cookie) = x.conn.get_input_focus() {
                        let _ = cookie.reply();
                    }
                    events.send(DesktopEvent::Done {
                        id,
                        at: Instant::now(),
                    });
                }
                PerformOutcome::Cancelled => {
                    events.send(DesktopEvent::Cancelled { id });
                }
                PerformOutcome::Failed(error) => {
                    eprintln!("dilo: input failed: {error}");
                    events.send(DesktopEvent::Cancelled { id });
                }
                PerformOutcome::UseHerdr(tab) => {
                    events.send(DesktopEvent::UseHerdr {
                        id,
                        generation: request_generation,
                        tab,
                    });
                }
                PerformOutcome::Notice(notice) => {
                    events.send(DesktopEvent::Notice {
                        id,
                        generation: request_generation,
                        notice,
                    });
                }
            }
        }
        DesktopRequest::WidgetStatus(status) => {
            if let Some(widget) = widget
                && widget.set_status(status).is_ok()
            {
                restack(overlay, Some(widget), ui);
            }
        }
    }
}
