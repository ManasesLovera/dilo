//! Transparent, override-redirect Cairo overlay with an empty input shape.

use std::cell::RefCell;

use cairo::{Context, Format, ImageSurface};
use x11rb::{
    connection::Connection as _,
    protocol::{Event, shape::ConnectionExt as _, xproto::*},
};

use super::{Result, X11, X11Error};
use crate::labels::{Label, Rect};

const MAX_PUT_IMAGE_BYTES: usize = 60_000;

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
        Ok(Self {
            x,
            window,
            colormap,
            width,
            height,
            frame: RefCell::new(CachedFrame {
                stride,
                pixels: vec![0; stride * height as usize],
            }),
        })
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

    pub fn draw(&self, labels: &[Label], notice: Option<&str>) -> Result<()> {
        let mut surface =
            ImageSurface::create(Format::ARgb32, self.width.into(), self.height.into())
                .map_err(|e| X11Error::Reply(e.to_string()))?;
        {
            let cr = Context::new(&surface).map_err(|e| X11Error::Reply(e.to_string()))?;
            cr.set_operator(cairo::Operator::Source);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
            cr.paint().map_err(|e| X11Error::Reply(e.to_string()))?;
            cr.set_operator(cairo::Operator::Over);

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
                    .min(self.width as f64 - radius)
                    .max(radius);
                let cy = (y as f64 + radius)
                    .min(self.height as f64 - radius)
                    .max(radius);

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
                let box_w = (ext.width() + 28.0).min(self.width as f64 - 40.0).max(40.0);
                let box_h = 44.0;
                cr.set_source_rgba(0.04, 0.04, 0.07, 0.86);
                cr.rectangle(20.0, 20.0, box_w, box_h);
                cr.fill().map_err(|e| X11Error::Reply(e.to_string()))?;

                cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
                cr.move_to(
                    34.0 - ext.x_bearing(),
                    20.0 + (box_h - ext.height()) * 0.5 - ext.y_bearing(),
                );
                cr.show_text(text)
                    .map_err(|e| X11Error::Reply(e.to_string()))?;
            }
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().map_err(|e| X11Error::Reply(e.to_string()))?;
        self.upload(&data, stride)?;
        self.frame.replace(CachedFrame {
            stride,
            pixels: data.to_vec(),
        });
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
