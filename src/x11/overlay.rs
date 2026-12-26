//! Transparent, override-redirect Cairo overlay with an empty input shape.

use std::cell::{Cell, RefCell};

use cairo::{Context, Format, ImageSurface};
use x11rb::{
    connection::Connection as _,
    protocol::{Event, shape::ConnectionExt as _, xproto::*},
};

use super::{Result, X11, X11Error};
use crate::labels::{Label, Rect};

const MAX_PUT_IMAGE_BYTES: usize = 60_000;
/// Extra pixels around each label rectangle to cover its circle and antialiasing.
const LABEL_MARGIN: i32 = 30;

struct CachedFrame {
    stride: usize,
    pixels: Vec<u8>,
}

/// Full-screen ARGB override-redirect window that passes all pointer input through.
pub struct Overlay<'a> {
    x: &'a X11,
    window: Window,
    colormap: Colormap,
    width: u16,
    height: u16,
    frame: RefCell<CachedFrame>,
    /// Screen area that currently holds drawn pixels, for clearing and Expose.
    content: Cell<Option<Rect>>,
    /// Bounding shape rectangles for labels/notice and the optional typed box.
    base_shape: RefCell<Vec<Rectangle>>,
    box_shape: RefCell<Option<Vec<Rectangle>>>,
}

fn union(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => {
            let left = a.x.min(b.x);
            let top = a.y.min(b.y);
            let right =
                a.x.saturating_add_unsigned(a.width)
                    .max(b.x.saturating_add_unsigned(b.width));
            let bottom =
                a.y.saturating_add_unsigned(a.height)
                    .max(b.y.saturating_add_unsigned(b.height));
            Some(Rect {
                x: left,
                y: top,
                width: u32::try_from(right.saturating_sub(left)).unwrap_or(0),
                height: u32::try_from(bottom.saturating_sub(top)).unwrap_or(0),
            })
        }
        (Some(rect), None) | (None, Some(rect)) => Some(rect),
        (None, None) => None,
    }
}

fn circle_rects(cx: f64, cy: f64, radius: f64) -> Vec<Rectangle> {
    let top = (cy - radius).floor() as i32;
    let bottom = (cy + radius).ceil() as i32;
    let mut rects = Vec::new();
    for py in top..bottom {
        let dy = (f64::from(py) + 0.5 - cy).abs();
        if dy >= radius {
            continue;
        }
        let half = (radius * radius - dy * dy).max(0.0).sqrt();
        let left = (cx - half).ceil() as i32;
        let right = (cx + half).floor() as i32;
        if right > left {
            rects.push(Rectangle {
                x: left.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                y: py.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                width: u16::try_from(right - left).unwrap_or(0),
                height: 1,
            });
        }
    }
    rects
}

fn label_radius(text: &str) -> f64 {
    let Ok(surface) = ImageSurface::create(Format::ARgb32, 1, 1) else {
        return 13.0;
    };
    let Ok(cr) = Context::new(&surface) else {
        return 13.0;
    };
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(14.0);
    cr.text_extents(text)
        .map_or(13.0, |ext| (ext.width() * 0.5 + 7.0).max(13.0))
}

fn notice_shape(width: u16, text: &str) -> Option<Rectangle> {
    let surface = ImageSurface::create(Format::ARgb32, 1, 1).ok()?;
    let cr = Context::new(&surface).ok()?;
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(18.0);
    let ext = cr.text_extents(text).ok()?;
    let box_w = (ext.width() + 28.0).min(f64::from(width) - 40.0).max(40.0);
    Some(Rectangle {
        x: 20,
        y: 20,
        width: u16::try_from(box_w.ceil() as i32).unwrap_or(0),
        height: 44,
    })
}

fn expand(rect: Rect, by: i32) -> Rect {
    Rect {
        x: rect.x.saturating_sub(by),
        y: rect.y.saturating_sub(by),
        width: rect.width.saturating_add((by.max(0) as u32) * 2),
        height: rect.height.saturating_add((by.max(0) as u32) * 2),
    }
}

impl<'a> Overlay<'a> {
    pub fn new(x: &'a X11) -> Result<Self> {
        let screen = &x.conn.setup().roots[x.screen_num];
        let visual = screen
            .allowed_depths
            .iter()
            .find(|d| d.depth == 32)
            .and_then(|d| {
                d.visuals
                    .iter()
                    .find(|v| v.class == VisualClass::TRUE_COLOR)
            })
            .ok_or_else(|| X11Error::Unsupported("no 32-bit ARGB visual".into()))?;

        let colormap = x.conn.generate_id()?;
        x.conn
            .create_colormap(ColormapAlloc::NONE, colormap, x.root, visual.visual_id)?
            .check()?;

        let window = x.conn.generate_id()?;
        x.conn
            .create_window(
                32,
                window,
                x.root,
                0,
                0,
                screen.width_in_pixels,
                screen.height_in_pixels,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.visual_id,
                &CreateWindowAux::new()
                    .background_pixel(0)
                    .border_pixel(0)
                    .override_redirect(1)
                    .colormap(colormap)
                    .event_mask(EventMask::EXPOSURE),
            )?
            .check()?;

        // Empty input shape so all clicks pass straight through to windows underneath.
        x.conn
            .shape_rectangles(
                x11rb::protocol::shape::SO::SET,
                x11rb::protocol::shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &[],
            )?
            .check()?;

        x.conn.map_window(window)?.check()?;
        x.conn
            .configure_window(
                window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )?
            .check()?;
        x.conn.flush()?;

        let width = screen.width_in_pixels;
        let height = screen.height_in_pixels;
        let stride = width as usize * 4;
        let overlay = Self {
            x,
            window,
            colormap,
            width,
            height,
            frame: RefCell::new(CachedFrame {
                stride,
                pixels: vec![0; stride * height as usize],
            }),
            content: Cell::new(None),
            base_shape: RefCell::new(Vec::new()),
            box_shape: RefCell::new(None),
        };
        overlay.apply_bounding()?;
        Ok(overlay)
    }

    /// Clips the window to the visible labels, notice or typed box with SHAPE, so
    /// transparent pixels show no black box without a compositor.
    fn apply_bounding(&self) -> Result<()> {
        let mut rects = self.base_shape.borrow().clone();
        if let Some(box_shape) = self.box_shape.borrow().as_ref() {
            rects.extend(box_shape.iter().copied());
        }
        self.x
            .conn
            .shape_rectangles(
                x11rb::protocol::shape::SO::SET,
                x11rb::protocol::shape::SK::BOUNDING,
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

    pub fn window(&self) -> Window {
        self.window
    }

    /// Re-raises the overlay above newly mapped windows.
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

    fn clip(&self, rect: Rect) -> Option<Rect> {
        let left = rect.x.max(0);
        let top = rect.y.max(0);
        let right = rect
            .x
            .saturating_add_unsigned(rect.width)
            .min(i32::from(self.width));
        let bottom = rect
            .y
            .saturating_add_unsigned(rect.height)
            .min(i32::from(self.height));
        let width = u32::try_from(right.saturating_sub(left)).ok()?;
        let height = u32::try_from(bottom.saturating_sub(top)).ok()?;
        (width > 0 && height > 0).then_some(Rect {
            x: left,
            y: top,
            width,
            height,
        })
    }

    fn content_bounds(&self, labels: &[Label], notice: Option<&str>) -> Option<Rect> {
        let mut bounds: Option<Rect> = None;
        for label in labels {
            bounds = union(bounds, Some(expand(label.rect, LABEL_MARGIN)));
        }
        if let Some(text) = notice {
            let box_w = ((text.chars().count() as f64 * 11.0 + 44.0)
                .min((f64::from(self.width) - 40.0).max(40.0))) as u32
                + 4;
            bounds = union(
                bounds,
                Some(Rect {
                    x: 18,
                    y: 18,
                    width: box_w,
                    height: 50,
                }),
            );
        }
        bounds
    }

    /// Draws the labels and optional notice. Only the changed screen rectangle is
    /// uploaded, so a couple of small labels do not repaint the whole screen.
    pub fn draw(&self, labels: &[Label], notice: Option<&str>) -> Result<()> {
        let new_content = self.content_bounds(labels, notice);
        let old_content = self.content.get();
        let dirty = union(old_content, new_content).and_then(|rect| self.clip(rect));
        let Some(dirty) = dirty else {
            return Ok(());
        };
        // Enlarge the shape before uploading pixels: without a compositor the
        // server discards pixels outside the current bounding shape.
        *self.base_shape.borrow_mut() = self.content_shape(labels, notice);
        *self.box_shape.borrow_mut() = None;
        self.apply_bounding()?;
        self.draw_region(dirty, labels, notice)?;
        self.content.set(new_content);
        Ok(())
    }

    fn draw_region(&self, dirty: Rect, labels: &[Label], notice: Option<&str>) -> Result<()> {
        let mut surface =
            ImageSurface::create(Format::ARgb32, dirty.width as i32, dirty.height as i32)
                .map_err(|e| X11Error::Reply(e.to_string()))?;
        {
            let cr = Context::new(&surface).map_err(|e| X11Error::Reply(e.to_string()))?;
            cr.set_operator(cairo::Operator::Source);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
            cr.paint().map_err(|e| X11Error::Reply(e.to_string()))?;
            cr.set_operator(cairo::Operator::Over);

            let offset_x = f64::from(dirty.x);
            let offset_y = f64::from(dirty.y);
            cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
            cr.set_font_size(14.0);
            for label in labels {
                let Rect { x, y, .. } = label.rect;
                let text = label.number.to_string();
                let ext = cr
                    .text_extents(&text)
                    .map_err(|e| X11Error::Reply(e.to_string()))?;
                let radius = (ext.width() * 0.5 + 7.0).max(13.0);
                let cx = (x as f64 + radius)
                    .min(f64::from(self.width) - radius)
                    .max(radius)
                    - offset_x;
                let cy = (y as f64 + radius)
                    .min(f64::from(self.height) - radius)
                    .max(radius)
                    - offset_y;

                cr.set_source_rgba(0.08, 0.08, 0.1, 0.80);
                cr.arc(cx, cy, radius, 0.0, std::f64::consts::TAU);
                cr.fill().map_err(|e| X11Error::Reply(e.to_string()))?;

                cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
                cr.move_to(
                    cx - ext.width() * 0.5 - ext.x_bearing(),
                    cy - ext.height() * 0.5 - ext.y_bearing(),
                );
                cr.show_text(&text)
                    .map_err(|e| X11Error::Reply(e.to_string()))?;
            }

            if let Some(text) = notice {
                cr.set_font_size(18.0);
                let ext = cr
                    .text_extents(text)
                    .map_err(|e| X11Error::Reply(e.to_string()))?;
                let box_w = (ext.width() + 28.0)
                    .min(f64::from(self.width) - 40.0)
                    .max(40.0);
                let box_h = 44.0;
                cr.set_source_rgba(0.04, 0.04, 0.07, 0.86);
                cr.rectangle(20.0 - offset_x, 20.0 - offset_y, box_w, box_h);
                cr.fill().map_err(|e| X11Error::Reply(e.to_string()))?;

                cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
                cr.move_to(
                    34.0 - offset_x - ext.x_bearing(),
                    20.0 - offset_y + (box_h - ext.height()) * 0.5 - ext.y_bearing(),
                );
                cr.show_text(text)
                    .map_err(|e| X11Error::Reply(e.to_string()))?;
            }
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().map_err(|e| X11Error::Reply(e.to_string()))?;
        self.upload_region(&data, stride, dirty)?;
        {
            let mut frame = self.frame.borrow_mut();
            let row_bytes = dirty.width as usize * 4;
            for row in 0..dirty.height as usize {
                let src = row * stride;
                let dst = (dirty.y as usize + row) * frame.stride + dirty.x as usize * 4;
                frame.pixels[dst..dst + row_bytes].copy_from_slice(&data[src..src + row_bytes]);
            }
        }
        Ok(())
    }

    /// Bounding shape rectangles for labels and an optional notice at the current font.
    fn content_shape(&self, labels: &[Label], notice: Option<&str>) -> Vec<Rectangle> {
        let mut rects = Vec::new();
        for label in labels {
            let text = label.number.to_string();
            let radius = label_radius(&text);
            let cx = (label.rect.x as f64 + radius)
                .min(f64::from(self.width) - radius)
                .max(radius);
            let cy = (label.rect.y as f64 + radius)
                .min(f64::from(self.height) - radius)
                .max(radius);
            rects.extend(circle_rects(cx, cy, radius));
        }
        if let Some(text) = notice
            && let Some(rect) = notice_shape(self.width, text)
        {
            rects.push(rect);
        }
        rects
    }

    /// Draws the small typed-command box near the top of the screen. The overlay
    /// keeps its empty input region, so the active window does not change.
    pub fn draw_box(&self, text: &str) -> Result<()> {
        let mut surface =
            ImageSurface::create(Format::ARgb32, self.width.into(), self.height.into())
                .map_err(|e| X11Error::Reply(e.to_string()))?;
        let box_rect;
        {
            let cr = Context::new(&surface).map_err(|e| X11Error::Reply(e.to_string()))?;
            cr.set_operator(cairo::Operator::Source);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
            cr.paint().map_err(|e| X11Error::Reply(e.to_string()))?;
            cr.set_operator(cairo::Operator::Over);

            let box_w: f64 = 560.0_f64.min((f64::from(self.width) - 32.0).max(120.0));
            let box_h: f64 = 46.0;
            let box_x: f64 = ((f64::from(self.width) - box_w) * 0.5).max(0.0);
            let box_y: f64 = 28.0;
            box_rect = Some(Rect {
                x: box_x.floor() as i32 - 2,
                y: box_y.floor() as i32 - 2,
                width: box_w.ceil() as u32 + 4,
                height: box_h.ceil() as u32 + 4,
            });

            cr.set_source_rgba(0.06, 0.06, 0.09, 0.92);
            cr.rectangle(box_x, box_y, box_w, box_h);
            cr.fill().map_err(|e| X11Error::Reply(e.to_string()))?;
            cr.set_source_rgba(0.45, 0.62, 1.0, 0.95);
            cr.set_line_width(1.5);
            cr.rectangle(box_x + 0.75, box_y + 0.75, box_w - 1.5, box_h - 1.5);
            cr.stroke().map_err(|e| X11Error::Reply(e.to_string()))?;

            let shown = format!("> {text}");
            cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
            cr.set_font_size(18.0);
            let ext = cr
                .text_extents(&shown)
                .map_err(|e| X11Error::Reply(e.to_string()))?;
            let text_x = box_x + 14.0;
            let text_y = box_y + (box_h + ext.height()) * 0.5 - 2.0;
            cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
            cr.move_to(text_x, text_y);
            cr.show_text(&shown)
                .map_err(|e| X11Error::Reply(e.to_string()))?;

            let caret_x = text_x + ext.x_advance().max(0.0) + 2.0;
            cr.set_source_rgba(0.45, 0.62, 1.0, 1.0);
            cr.rectangle(caret_x, box_y + 12.0, 2.0, box_h - 24.0);
            cr.fill().map_err(|e| X11Error::Reply(e.to_string()))?;
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().map_err(|e| X11Error::Reply(e.to_string()))?;
        // The box replaces any labels; clear their shape rectangles too and set
        // the box shape before uploading its pixels.
        *self.base_shape.borrow_mut() = Vec::new();
        *self.box_shape.borrow_mut() = box_rect.map(|rect| {
            vec![Rectangle {
                x: (rect.x + 2).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                y: (rect.y + 2).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                width: rect.width.saturating_sub(4) as u16,
                height: rect.height.saturating_sub(4) as u16,
            }]
        });
        self.apply_bounding()?;
        self.upload(&data, stride)?;
        self.frame.replace(CachedFrame {
            stride,
            pixels: data.to_vec(),
        });
        self.content.set(box_rect.and_then(|rect| self.clip(rect)));
        Ok(())
    }

    /// Re-uploads the cached Cairo frame after the server invalidates the overlay.
    pub fn handle_event(&self, event: &Event) -> Result<bool> {
        if let Event::Expose(expose) = event
            && expose.window == self.window
            && expose.count == 0
        {
            let frame = self.frame.borrow();
            self.upload(&frame.pixels, frame.stride)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn clear(&self) -> Result<()> {
        self.draw(&[], None)
    }

    fn upload_region(&self, data: &[u8], stride: usize, dirty: Rect) -> Result<()> {
        if stride == 0 || dirty.width == 0 || dirty.height == 0 {
            return Ok(());
        }
        let gc = self.x.conn.generate_id()?;
        self.x
            .conn
            .create_gc(gc, self.window, &CreateGCAux::new())?
            .check()?;
        let row_stride = dirty.width as usize * 4;
        let row_bytes = dirty.width as usize * 4;
        let rows_per_request = (MAX_PUT_IMAGE_BYTES / row_bytes.max(1))
            .max(1)
            .min(dirty.height as usize);
        let result = (|| -> Result<()> {
            for y in (0..dirty.height as usize).step_by(rows_per_request) {
                let rows = rows_per_request.min(dirty.height as usize - y);
                let start = y * stride;
                let end = start + rows * row_stride;
                self.x
                    .conn
                    .put_image(
                        ImageFormat::Z_PIXMAP,
                        self.window,
                        gc,
                        dirty.width as u16,
                        rows as u16,
                        dirty.x as i16,
                        (dirty.y as usize + y) as i16,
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
            .min(self.height as usize);
        let result = (|| -> Result<()> {
            for y in (0..self.height as usize).step_by(rows_per_request) {
                let rows = rows_per_request.min(self.height as usize - y);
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

impl Drop for Overlay<'_> {
    fn drop(&mut self) {
        let _ = self.x.conn.destroy_window(self.window);
        let _ = self.x.conn.free_colormap(self.colormap);
        let _ = self.x.conn.flush();
    }
}
