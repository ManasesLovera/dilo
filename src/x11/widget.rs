//! Floating Dilo logo: a small always-on-top ARGB window at the top center of
//! the primary monitor. It shows the exact pixel art logo and, outside Idle, a
//! rounded gray pill with a status word and a round stop button.
//!
//! The SHAPE extension clips both the bounding and input regions to the visible
//! logo pixels and pill, so transparent areas render nothing without a
//! compositor and pass clicks through.

use std::{
    cell::{Cell, RefCell},
    f64::consts::TAU,
};

use cairo::{Antialias, Context, FontSlant, FontWeight, Format, ImageSurface, Operator};
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        randr::{ConnectionExt as _, NotifyMask},
        shape::{ConnectionExt as _, SK, SO},
        xproto::*,
    },
};

use super::{Result, X11, X11Error};
use crate::{command::Lang, labels::Rect, logo, widget::WidgetStatus};

/// Margin between the top of the primary monitor and the logo.
pub const TOP_MARGIN: i32 = 12;
/// Height of the status pill.
pub const PILL_HEIGHT: i32 = 28;
/// Gap between the bottom of the logo and the top of the pill.
pub const PILL_GAP: i32 = 4;
const PILL_PAD_LEFT: i32 = 11;
const PILL_TEXT_STOP_GAP: i32 = 9;
const STOP_DIAMETER: i32 = 20;
const STOP_RADIUS: i32 = STOP_DIAMETER / 2;
const PILL_PAD_RIGHT: i32 = 4;
const PILL_FONT_SIZE: f64 = 13.0;
/// Minimum window width so every status word fits at scale 1.
pub const MIN_WIDTH: i32 = 220;
const MAX_SCALE: u32 = 8;
const MAX_PUT_IMAGE_BYTES: usize = 60_000;

/// What a click on the widget does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WidgetClick {
    /// Same as `Super+Space`.
    Hotkey,
    /// Same as `para`/`stop`.
    Stop,
}

#[derive(Clone, Copy, Debug, Default)]
struct PillLayout {
    x: i32,
    y: i32,
    width: i32,
    text_x: i32,
    stop_x: i32,
    stop_y: i32,
}

impl PillLayout {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && x < self.x.saturating_add(self.width)
            && y < self.y.saturating_add(PILL_HEIGHT)
    }

    fn stop_contains(&self, x: i32, y: i32) -> bool {
        let dx = i64::from(x) - i64::from(self.stop_x);
        let dy = i64::from(y) - i64::from(self.stop_y);
        dx * dx + dy * dy <= i64::from(STOP_RADIUS) * i64::from(STOP_RADIUS)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Layout {
    logo_x: i32,
    logo_size: i32,
    pill: Option<PillLayout>,
}

struct CachedFrame {
    pixels: Vec<u8>,
}

/// Floating pixel art logo with a status pill.
pub struct FloatingLogo<'a> {
    x: &'a X11,
    window: Window,
    colormap: Colormap,
    scale: u32,
    language: Lang,
    width: u16,
    height: u16,
    origin: Cell<(i32, i32)>,
    status: Cell<WidgetStatus>,
    layout: Cell<Layout>,
    frame: RefCell<CachedFrame>,
}

/// Window size for a logo `scale`, in pixels.
pub fn size(scale: u32) -> (u16, u16) {
    let scale = scale.clamp(1, MAX_SCALE);
    let logo_size = logo::SIZE as i32 * scale as i32;
    let width = logo_size.max(MIN_WIDTH);
    let height = logo_size + PILL_GAP + PILL_HEIGHT;
    (
        u16::try_from(width).unwrap_or(u16::MAX),
        u16::try_from(height).unwrap_or(u16::MAX),
    )
}

/// Top-left window origin on `monitor`: horizontally centered, small top margin.
pub fn origin_on(monitor: Rect, scale: u32) -> (i32, i32) {
    let (width, _) = size(scale);
    let offset = (i32::try_from(monitor.width).unwrap_or(i32::MAX) - i32::from(width)) / 2;
    let x = monitor.x.saturating_add(offset.max(0));
    let y = monitor.y.saturating_add(TOP_MARGIN);
    (x, y)
}

/// Rows of a capsule (rounded rectangle with semicircular ends) as
/// `(row, left, width)`.
fn capsule_rows(width: i32, height: i32) -> Vec<(i32, i32, i32)> {
    let radius = height as f64 / 2.0;
    let width_f = width as f64;
    let mut rows = Vec::with_capacity(height.max(0) as usize);
    for row in 0..height {
        let dy = (row as f64 + 0.5 - radius).abs();
        let bump = (radius * radius - dy * dy).max(0.0).sqrt();
        let left = (radius - bump).ceil() as i32;
        let right = (width_f - radius + bump).floor() as i32;
        if right > left {
            rows.push((row, left, right - left));
        }
    }
    rows
}

fn measure_word(word: &str) -> Result<f64> {
    let surface = ImageSurface::create(Format::ARgb32, 1, 1)
        .map_err(|error| X11Error::Reply(error.to_string()))?;
    let cr = Context::new(&surface).map_err(|error| X11Error::Reply(error.to_string()))?;
    cr.select_font_face("Sans", FontSlant::Normal, FontWeight::Bold);
    cr.set_font_size(PILL_FONT_SIZE);
    cr.text_extents(word)
        .map(|extents| extents.x_advance().max(extents.width()))
        .map_err(|error| X11Error::Reply(error.to_string()))
}

fn palette(argb: [u8; 4]) -> (f64, f64, f64, f64) {
    let [a, r, g, b] = argb;
    (
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
        f64::from(a) / 255.0,
    )
}

impl<'a> FloatingLogo<'a> {
    pub fn new(x: &'a X11, scale: u32, language: Lang) -> Result<Self> {
        let scale = scale.clamp(1, MAX_SCALE);
        let (width, height) = size(scale);
        let screen = &x.conn.setup().roots[x.screen_num];
        let visual = screen
            .allowed_depths
            .iter()
            .find(|depth| depth.depth == 32)
            .and_then(|depth| {
                depth
                    .visuals
                    .iter()
                    .find(|visual| visual.class == VisualClass::TRUE_COLOR)
            })
            .ok_or_else(|| X11Error::Unsupported("no 32-bit ARGB visual".into()))?;

        let colormap = x.conn.generate_id()?;
        x.conn
            .create_colormap(ColormapAlloc::NONE, colormap, x.root, visual.visual_id)?
            .check()?;

        let monitor = primary_monitor(x);
        let (origin_x, origin_y) = origin_on(monitor, scale);
        let window = x.conn.generate_id()?;
        x.conn
            .create_window(
                32,
                window,
                x.root,
                clamp_coord(origin_x),
                clamp_coord(origin_y),
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.visual_id,
                &CreateWindowAux::new()
                    .background_pixel(0)
                    .border_pixel(0)
                    .override_redirect(1)
                    .colormap(colormap)
                    .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS),
            )?
            .check()?;

        let widget = Self {
            x,
            window,
            colormap,
            scale,
            language,
            width,
            height,
            origin: Cell::new((origin_x, origin_y)),
            status: Cell::new(WidgetStatus::Idle),
            layout: Cell::new(Layout::default()),
            frame: RefCell::new(CachedFrame { pixels: Vec::new() }),
        };
        let layout = widget.layout_for(WidgetStatus::Idle)?;
        widget.layout.set(layout);
        widget.apply_shapes(&layout)?;
        widget.render(&layout)?;

        x.conn.map_window(window)?.check()?;
        x.conn
            .configure_window(
                window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )?
            .check()?;
        // Watch RandR so the widget follows primary monitor changes.
        let _ = x.conn.randr_select_input(
            x.root,
            NotifyMask::SCREEN_CHANGE
                | NotifyMask::CRTC_CHANGE
                | NotifyMask::OUTPUT_CHANGE
                | NotifyMask::OUTPUT_PROPERTY,
        );
        x.conn.flush()?;
        let _ = x.conn.get_input_focus()?.reply();
        Ok(widget)
    }

    pub fn window(&self) -> Window {
        self.window
    }

    pub fn status(&self) -> WidgetStatus {
        self.status.get()
    }

    pub fn origin(&self) -> (i32, i32) {
        self.origin.get()
    }

    pub fn geometry(&self) -> Rect {
        let (x, y) = self.origin.get();
        Rect {
            x,
            y,
            width: u32::from(self.width),
            height: u32::from(self.height),
        }
    }

    pub fn scale(&self) -> u32 {
        self.scale
    }

    pub fn covers_screen_point(&self, x: i32, y: i32) -> bool {
        let (ox, oy) = self.origin.get();
        x >= ox
            && y >= oy
            && x < ox.saturating_add(i32::from(self.width))
            && y < oy.saturating_add(i32::from(self.height))
    }

    fn layout_for(&self, status: WidgetStatus) -> Result<Layout> {
        let logo_size = logo::SIZE as i32 * self.scale as i32;
        let logo_x = (i32::from(self.width) - logo_size) / 2;
        let Some(word) = status.word(self.language) else {
            return Ok(Layout {
                logo_x,
                logo_size,
                pill: None,
            });
        };
        let text_width = measure_word(word)?.ceil() as i32;
        let pill_width =
            PILL_PAD_LEFT + text_width + PILL_TEXT_STOP_GAP + STOP_DIAMETER + PILL_PAD_RIGHT;
        let pill_width = pill_width.min(i32::from(self.width));
        let pill_x = (i32::from(self.width) - pill_width) / 2;
        let pill_y = logo_size + PILL_GAP;
        Ok(Layout {
            logo_x,
            logo_size,
            pill: Some(PillLayout {
                x: pill_x,
                y: pill_y,
                width: pill_width,
                text_x: pill_x + PILL_PAD_LEFT,
                stop_x: pill_x + pill_width - PILL_PAD_RIGHT - STOP_RADIUS,
                stop_y: pill_y + PILL_HEIGHT / 2,
            }),
        })
    }

    /// Changes the visible state. Idle to Idle (or any unchanged state) does no
    /// drawing, so the widget stays quiet while Idle.
    pub fn set_status(&self, status: WidgetStatus) -> Result<()> {
        if status == self.status.get() {
            return Ok(());
        }
        let layout = self.layout_for(status)?;
        self.status.set(status);
        self.layout.set(layout);
        self.apply_shapes(&layout)?;
        self.render(&layout)?;
        Ok(())
    }

    pub fn raise(&self) -> Result<()> {
        self.x
            .conn
            .configure_window(
                self.window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )?
            .check()?;
        self.x.conn.flush()?;
        Ok(())
    }

    /// Centers the widget again on the primary monitor after a monitor change.
    pub fn reposition(&self) -> Result<()> {
        let monitor = primary_monitor(self.x);
        let origin = origin_on(monitor, self.scale);
        if origin == self.origin.get() {
            return Ok(());
        }
        self.origin.set(origin);
        self.x
            .conn
            .configure_window(
                self.window,
                &ConfigureWindowAux::new().x(origin.0).y(origin.1),
            )?
            .check()?;
        self.x.conn.flush()?;
        Ok(())
    }

    /// Resolves a pointer press in window coordinates into a widget action.
    pub fn click_at(&self, x: i32, y: i32) -> Option<WidgetClick> {
        let layout = self.layout.get();
        if let Some(pill) = layout.pill
            && pill.contains(x, y)
        {
            return pill.stop_contains(x, y).then_some(WidgetClick::Stop);
        }
        if x >= layout.logo_x
            && y >= 0
            && x < layout.logo_x.saturating_add(layout.logo_size)
            && y < layout.logo_size
        {
            return Some(WidgetClick::Hotkey);
        }
        None
    }

    /// Empties the input region so a synthetic click reaches the app below.
    pub fn suspend_input(&self) -> Result<()> {
        self.x
            .conn
            .shape_rectangles(
                SO::SET,
                SK::INPUT,
                ClipOrdering::UNSORTED,
                self.window,
                0,
                0,
                &[],
            )?
            .check()?;
        self.x.conn.flush()?;
        let _ = self.x.conn.get_input_focus()?.reply();
        Ok(())
    }

    /// Restores the input region to the visible logo and pill.
    pub fn restore_input(&self) -> Result<()> {
        let rects = self.shape_rects(&self.layout.get());
        self.x
            .conn
            .shape_rectangles(
                SO::SET,
                SK::INPUT,
                ClipOrdering::UNSORTED,
                self.window,
                0,
                0,
                &rects,
            )?
            .check()?;
        self.x.conn.flush()?;
        Ok(())
    }

    fn apply_shapes(&self, layout: &Layout) -> Result<()> {
        let rects = self.shape_rects(layout);
        for kind in [SK::BOUNDING, SK::INPUT] {
            self.x
                .conn
                .shape_rectangles(
                    SO::SET,
                    kind,
                    ClipOrdering::UNSORTED,
                    self.window,
                    0,
                    0,
                    &rects,
                )?
                .check()?;
        }
        self.x.conn.flush()?;
        Ok(())
    }

    fn shape_rects(&self, layout: &Layout) -> Vec<Rectangle> {
        let scale = self.scale as i32;
        let mut rects = Vec::new();
        for y in 0..logo::SIZE {
            let mut x = 0;
            while x < logo::SIZE {
                let Some(argb) = logo::pixel_argb(x, y) else {
                    break;
                };
                if argb[0] == 0 {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < logo::SIZE && logo::pixel_argb(x, y).is_some_and(|pixel| pixel[0] != 0) {
                    x += 1;
                }
                rects.push(Rectangle {
                    x: clamp_coord(layout.logo_x + start as i32 * scale),
                    y: clamp_coord(y as i32 * scale),
                    width: (x - start) as u16 * scale as u16,
                    height: scale as u16,
                });
            }
        }
        if let Some(pill) = layout.pill {
            for (row, left, width) in capsule_rows(pill.width, PILL_HEIGHT) {
                rects.push(Rectangle {
                    x: clamp_coord(pill.x + left),
                    y: clamp_coord(pill.y + row),
                    width: u16::try_from(width).unwrap_or(0),
                    height: 1,
                });
            }
        }
        rects
    }

    fn render(&self, layout: &Layout) -> Result<()> {
        let mut surface = ImageSurface::create(
            Format::ARgb32,
            i32::from(self.width),
            i32::from(self.height),
        )
        .map_err(|error| X11Error::Reply(error.to_string()))?;
        {
            let cr = Context::new(&surface).map_err(|error| X11Error::Reply(error.to_string()))?;
            cr.set_operator(Operator::Source);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
            cr.paint()
                .map_err(|error| X11Error::Reply(error.to_string()))?;
            cr.set_operator(Operator::Over);

            // Exact pixel art at integer scale, nearest neighbor only.
            cr.set_antialias(Antialias::None);
            let scale = self.scale as i32;
            for y in 0..logo::SIZE {
                for x in 0..logo::SIZE {
                    let Some(argb) = logo::pixel_argb(x, y) else {
                        continue;
                    };
                    if argb[0] == 0 {
                        continue;
                    }
                    let (r, g, b, a) = palette(argb);
                    cr.set_source_rgba(r, g, b, a);
                    cr.rectangle(
                        f64::from(layout.logo_x + x as i32 * scale),
                        f64::from(y as i32 * scale),
                        f64::from(scale),
                        f64::from(scale),
                    );
                    cr.fill()
                        .map_err(|error| X11Error::Reply(error.to_string()))?;
                }
            }

            if let (Some(pill), Some(word)) = (layout.pill, self.status.get().word(self.language)) {
                cr.set_antialias(Antialias::None);
                cr.set_source_rgb(0.29, 0.31, 0.35);
                for (row, left, width) in capsule_rows(pill.width, PILL_HEIGHT) {
                    cr.rectangle(
                        f64::from(pill.x + left),
                        f64::from(pill.y + row),
                        f64::from(width),
                        1.0,
                    );
                }
                cr.fill()
                    .map_err(|error| X11Error::Reply(error.to_string()))?;

                cr.set_antialias(Antialias::Default);
                // Round stop button with a white stop square inside.
                cr.set_source_rgb(0.898, 0.282, 0.302);
                cr.arc(
                    f64::from(pill.stop_x),
                    f64::from(pill.stop_y),
                    f64::from(STOP_RADIUS),
                    0.0,
                    TAU,
                );
                cr.fill()
                    .map_err(|error| X11Error::Reply(error.to_string()))?;
                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.rectangle(
                    f64::from(pill.stop_x - 4),
                    f64::from(pill.stop_y - 4),
                    8.0,
                    8.0,
                );
                cr.fill()
                    .map_err(|error| X11Error::Reply(error.to_string()))?;

                cr.select_font_face("Sans", FontSlant::Normal, FontWeight::Bold);
                cr.set_font_size(PILL_FONT_SIZE);
                let extents = cr
                    .text_extents(word)
                    .map_err(|error| X11Error::Reply(error.to_string()))?;
                let text_y = f64::from(pill.y) + (f64::from(PILL_HEIGHT) - extents.height()) / 2.0
                    - extents.y_bearing();
                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.move_to(f64::from(pill.text_x) - extents.x_bearing(), text_y);
                cr.show_text(word)
                    .map_err(|error| X11Error::Reply(error.to_string()))?;
            }
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface
            .data()
            .map_err(|error| X11Error::Reply(error.to_string()))?;
        self.upload(&data, stride)?;
        self.frame.replace(CachedFrame {
            pixels: data.to_vec(),
        });
        Ok(())
    }

    /// Re-uploads the cached frame after the server exposes the window; no redraw.
    pub fn handle_event(&self, event: &Event) -> Result<bool> {
        if let Event::Expose(expose) = event
            && expose.window == self.window
            && expose.count == 0
        {
            let frame = self.frame.borrow();
            self.upload(&frame.pixels, usize::from(self.width) * 4)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn upload(&self, data: &[u8], stride: usize) -> Result<()> {
        if stride == 0 {
            return Ok(());
        }
        let gc = self.x.conn.generate_id()?;
        self.x
            .conn
            .create_gc(gc, self.window, &CreateGCAux::new())?
            .check()?;
        let rows_per_request = (MAX_PUT_IMAGE_BYTES / stride)
            .max(1)
            .min(usize::from(self.height));
        let result = (|| -> Result<()> {
            for y in (0..usize::from(self.height)).step_by(rows_per_request) {
                let rows = rows_per_request.min(usize::from(self.height) - y);
                let start = y * stride;
                let end = start + rows * stride;
                self.x
                    .conn
                    .put_image(
                        ImageFormat::Z_PIXMAP,
                        self.window,
                        gc,
                        self.width,
                        rows as u16,
                        0,
                        y as i16,
                        0,
                        32,
                        &data[start..end],
                    )?
                    .check()?;
            }
            Ok(())
        })();
        let _ = self.x.conn.free_gc(gc);
        let _ = self.x.conn.flush();
        result
    }
}

impl Drop for FloatingLogo<'_> {
    fn drop(&mut self) {
        let _ = self.x.conn.destroy_window(self.window);
        let _ = self.x.conn.free_colormap(self.colormap);
        let _ = self.x.conn.flush();
    }
}

fn clamp_coord(value: i32) -> i16 {
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

fn primary_monitor(x: &X11) -> Rect {
    x.monitors()
        .ok()
        .and_then(|monitors| {
            monitors
                .iter()
                .find(|monitor| monitor.primary)
                .or_else(|| monitors.first())
                .map(|monitor| monitor.geometry)
        })
        .or_else(|| x.root_geometry().ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_geometry_is_top_center_at_2x() {
        assert_eq!(size(2), (220, 96));
        let monitor = Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 800,
        };
        assert_eq!(origin_on(monitor, 2), (530, 12));
        let (width, _) = size(2);
        let logo_x = 530 + (i32::from(width) - 64) / 2;
        assert_eq!(logo_x, 608);
        assert_eq!(logo_x + 32, 1280 / 2);
    }

    #[test]
    fn scale_changes_logo_size_and_other_monitors_move_the_origin() {
        assert_eq!(size(1), (220, 64));
        assert_eq!(size(4), (220, 160));
        assert_eq!(size(8), (256, 288));
        let right = Rect {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(origin_on(right, 2), (1920 + 850, 12));
        let left = Rect {
            x: -1920,
            y: 100,
            width: 1920,
            height: 1080,
        };
        assert_eq!(origin_on(left, 2), (-1920 + 850, 112));
    }

    #[test]
    fn capsule_rows_cover_the_pill_without_a_black_corner() {
        let rows = capsule_rows(119, PILL_HEIGHT);
        assert_eq!(rows.len(), PILL_HEIGHT as usize);
        assert_eq!(rows.first().unwrap().0, 0);
        assert_eq!(rows.last().unwrap().0, PILL_HEIGHT - 1);
        let middle = rows
            .iter()
            .find(|(row, _, _)| *row == PILL_HEIGHT / 2)
            .unwrap();
        assert!(middle.2 >= 115, "middle pill row too narrow: {middle:?}");
        assert!(rows.first().unwrap().2 < middle.2, "ends must be rounded");
    }
}
