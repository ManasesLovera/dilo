//! The label type; numbering and filtering belong here too.

pub mod atspi;
pub mod grid;

/// A rectangle in X11 root window pixels.
///
/// Producers convert to these coordinates (window coordinates plus the window origin).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn center(&self) -> (i32, i32) {
        (
            self.x.saturating_add_unsigned(self.width / 2),
            self.y.saturating_add_unsigned(self.height / 2),
        )
    }
}

/// What `click <number>` does with a label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Click the center of the rectangle through XTEST.
    Point,
    /// Show a finer grid inside the rectangle. `level` is the level to show next.
    Zoom { level: u8 },
    /// Ask the browser extension to activate its element.
    Browser { element: u64 },
}

/// One numbered item on screen. It deliberately carries no element name or page text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label {
    pub number: u32,
    pub rect: Rect,
    pub target: Target,
}
