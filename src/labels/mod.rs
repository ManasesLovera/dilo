//! Label filtering, coordinate conversion, de-duplication and numbering.

use std::collections::HashSet;

use ::atspi::{ObjectRefOwned, Role, State, StateSet};

pub mod atspi;
pub mod grid;

/// A rectangle in desktop coordinates: root window pixels on X11, stage units on GNOME.
///
/// Producers convert to these coordinates (window coordinates plus the window origin).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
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

    fn intersection(self, other: Self) -> Option<Self> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self
            .x
            .saturating_add_unsigned(self.width)
            .min(other.x.saturating_add_unsigned(other.width));
        let bottom = self
            .y
            .saturating_add_unsigned(self.height)
            .min(other.y.saturating_add_unsigned(other.height));
        let width = u32::try_from(right.saturating_sub(left)).ok()?;
        let height = u32::try_from(bottom.saturating_sub(top)).ok()?;
        (width > 0 && height > 0).then_some(Self {
            x: left,
            y: top,
            width,
            height,
        })
    }
}

/// The surface an application draws on, where that is not simply its visible window.
///
/// On GNOME the buffer can include a shadow, and applications measure in their own
/// units; see "Mapping AT-SPI coordinates" in `docs/gnome-dbus.md`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Surface {
    /// The whole surface in desktop coordinates, shadow included.
    pub buffer: Rect,
    /// Desktop units per application unit. Always finite and positive.
    pub scale: f64,
}

// `scale` is never NaN, so equality is total.
impl Eq for Surface {}

impl Surface {
    /// The desktop position of the application's (0, 0), found by comparing the size
    /// it reports for its window with the visible `frame` and with the buffer. `None`
    /// if the size fits neither.
    pub fn origin(&self, frame: Rect, width: i32, height: i32) -> Option<(i32, i32)> {
        let fits = |rect: Rect| {
            let close =
                |own: i32, size: u32| (f64::from(own) * self.scale - f64::from(size)).abs() <= 2.0;
            close(width, rect.width) && close(height, rect.height)
        };
        [frame, self.buffer]
            .into_iter()
            .find(|rect| fits(*rect))
            .map(|rect| (rect.x, rect.y))
    }

    /// Converts application coordinates to desktop coordinates, rounding once.
    pub fn to_desktop(&self, origin: (i32, i32), rect: Rect) -> Rect {
        // Float to integer casts saturate, so absurd extents cannot wrap around.
        let position =
            |start: i32, own: i32| (f64::from(start) + f64::from(own) * self.scale).round() as i32;
        let size = |own: u32| (f64::from(own) * self.scale).round() as u32;
        Rect {
            x: position(origin.0, rect.x),
            y: position(origin.1, rect.y),
            width: size(rect.width),
            height: size(rect.height),
        }
    }
}

/// What `click <number>` does with a label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Click the center of the rectangle with synthetic pointer input.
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

/// The non-textual accessible data needed to make a label.
///
/// `rect` is relative to the accessible window, never to the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    pub id: ObjectRefOwned,
    pub role: Role,
    pub states: StateSet,
    pub rect: Rect,
}

/// Roles included in a bulk Collection query for interactive controls.
pub(crate) fn clickable_roles() -> &'static [Role] {
    &[
        Role::Button,
        Role::CheckBox,
        Role::CheckMenuItem,
        Role::ComboBox,
        Role::Entry,
        Role::Link,
        Role::ListItem,
        Role::Menu,
        Role::MenuItem,
        Role::PageTab,
        Role::PasswordText,
        Role::PushButtonMenu,
        Role::RadioButton,
        Role::RadioMenuItem,
        Role::ScrollBar,
        Role::Slider,
        Role::SpinButton,
        Role::TableCell,
        Role::TearoffMenuItem,
        Role::Text,
        Role::ToggleButton,
        Role::TreeItem,
    ]
}

/// Whether an accessible role can represent a control the user can click or focus.
pub fn clickable_role(role: Role, states: &StateSet) -> bool {
    match role {
        Role::Text => states.contains(State::Editable) || states.contains(State::Focusable),
        _ => clickable_roles().contains(&role),
    }
}

/// Whether a control is both exposed on screen and able to receive interaction.
pub fn visible_and_enabled(role: Role, states: &StateSet) -> bool {
    clickable_role(role, states)
        && states.contains(State::Visible)
        && states.contains(State::Showing)
        && states.contains(State::Enabled)
        && states.contains(State::Sensitive)
}

/// Convert AT-SPI window coordinates to desktop coordinates using the supplied origin.
///
/// No screen-coordinate AT-SPI query is involved in this conversion.
pub fn window_to_root(rect: Rect, window_origin: (i32, i32)) -> Rect {
    Rect {
        x: window_origin.0.saturating_add(rect.x),
        y: window_origin.1.saturating_add(rect.y),
        ..rect
    }
}

/// Filter visible controls, clip them to the window, remove repeated accessible IDs,
/// and number the remainder in top-to-bottom, left-to-right reading order.
pub fn make_labels(window: Rect, elements: impl IntoIterator<Item = Element>) -> Vec<Label> {
    let local_window = Rect {
        x: 0,
        y: 0,
        ..window
    };
    let mut seen = HashSet::new();
    let visible: Vec<Element> = elements
        .into_iter()
        .filter(|element| visible_and_enabled(element.role, &element.states))
        .filter(|element| seen.insert(element.id.clone()))
        .filter_map(|mut element| {
            element.rect = element.rect.intersection(local_window)?;
            Some(element)
        })
        .collect();

    reading_order(visible)
        .into_iter()
        .enumerate()
        .map(|(index, element)| Label {
            number: (index + 1) as u32,
            rect: window_to_root(element.rect, (window.x, window.y)),
            target: Target::Point,
        })
        .collect()
}

struct Row {
    top: i32,
    bottom: i32,
    left: i32,
    elements: Vec<Element>,
}

impl Row {
    fn new(element: Element) -> Self {
        Self {
            top: element.rect.y,
            bottom: element.rect.y.saturating_add_unsigned(element.rect.height),
            left: element.rect.x,
            elements: vec![element],
        }
    }

    fn overlaps(&self, element: &Element) -> bool {
        let top = element.rect.y;
        let bottom = top.saturating_add_unsigned(element.rect.height);
        top < self.bottom && self.top < bottom
    }

    fn add(&mut self, element: Element) {
        self.top = self.top.min(element.rect.y);
        self.bottom = self
            .bottom
            .max(element.rect.y.saturating_add_unsigned(element.rect.height));
        self.left = self.left.min(element.rect.x);
        self.elements.push(element);
    }

    fn merge(&mut self, other: Self) {
        self.top = self.top.min(other.top);
        self.bottom = self.bottom.max(other.bottom);
        self.left = self.left.min(other.left);
        self.elements.extend(other.elements);
    }
}

fn reading_order(elements: Vec<Element>) -> Vec<Element> {
    let mut rows: Vec<Row> = Vec::new();
    for element in elements {
        let overlapping = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.overlaps(&element).then_some(index))
            .collect::<Vec<_>>();
        if let Some((&first, rest)) = overlapping.split_first() {
            for &index in rest.iter().rev() {
                let row = rows.remove(index);
                rows[first].merge(row);
            }
            rows[first].add(element);
        } else {
            rows.push(Row::new(element));
        }
    }
    rows.sort_by_key(|row| (row.top, row.left));
    for row in &mut rows {
        row.elements.sort_by(|left, right| {
            (left.rect.x, left.rect.y)
                .cmp(&(right.rect.x, right.rect.y))
                .then_with(|| left.id.path_as_str().cmp(right.id.path_as_str()))
        });
    }
    rows.into_iter().flat_map(|row| row.elements).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn states() -> StateSet {
        StateSet::new(State::Visible | State::Showing | State::Enabled | State::Sensitive)
    }

    fn element(id: &'static str, role: Role, x: i32, y: i32) -> Element {
        Element {
            id: ObjectRefOwned::from_static_str_unchecked(":1.2", id),
            role,
            states: states(),
            rect: Rect {
                x,
                y,
                width: 40,
                height: 20,
            },
        }
    }

    #[test]
    fn filtering_requires_a_clickable_role_and_interactive_states() {
        assert!(visible_and_enabled(Role::Button, &states()));
        assert!(visible_and_enabled(Role::Entry, &states()));
        assert!(visible_and_enabled(Role::Menu, &states()));
        assert!(visible_and_enabled(
            Role::Text,
            &StateSet::new(
                State::Visible
                    | State::Showing
                    | State::Enabled
                    | State::Sensitive
                    | State::Editable
            )
        ));
        assert!(!visible_and_enabled(Role::Label, &states()));
        assert!(!visible_and_enabled(Role::Text, &states()));

        for hidden in [State::Visible, State::Showing] {
            let without = StateSet::from_iter(states().iter().filter(|state| *state != hidden));
            assert!(!visible_and_enabled(Role::Button, &without));
        }
        for disabled in [State::Enabled, State::Sensitive] {
            let without = StateSet::from_iter(states().iter().filter(|state| *state != disabled));
            assert!(!visible_and_enabled(Role::Button, &without));
        }
    }

    #[test]
    fn numbering_is_reading_order_and_duplicate_ids_are_removed() {
        let window = Rect {
            x: 100,
            y: 200,
            width: 500,
            height: 400,
        };
        let duplicate = element("/b", Role::Button, 30, 10);
        let labels = make_labels(
            window,
            vec![
                element("/c", Role::Button, 10, 40),
                duplicate.clone(),
                element("/a", Role::Button, 10, 10),
                duplicate,
                element("/label", Role::Label, 0, 0),
            ],
        );

        assert_eq!(labels.len(), 3);
        assert_eq!(
            labels.iter().map(|label| label.number).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(labels[0].rect.x, 110);
        assert_eq!(labels[1].rect.x, 130);
        assert_eq!(labels[2].rect.y, 240);
    }

    #[test]
    fn vertically_overlapping_controls_form_a_left_to_right_row() {
        let window = Rect {
            x: 0,
            y: 0,
            width: 500,
            height: 400,
        };
        let mut tall_right = element("/right", Role::Button, 66, 0);
        tall_right.rect.height = 40;
        let labels = make_labels(
            window,
            vec![tall_right, element("/left", Role::Button, 0, 8)],
        );
        assert_eq!(labels.len(), 2);
        assert_eq!((labels[0].rect.x, labels[0].number), (0, 1));
        assert_eq!((labels[1].rect.x, labels[1].number), (66, 2));
    }

    #[test]
    fn coordinates_use_window_origin_and_clip_to_the_window() {
        let origin = Rect {
            x: 1_200,
            y: -300,
            width: 200,
            height: 100,
        };
        let labels = make_labels(
            origin,
            vec![Element {
                rect: Rect {
                    x: -10,
                    y: 80,
                    width: 30,
                    height: 40,
                },
                ..element("/partial", Role::Button, 0, 0)
            }],
        );
        assert_eq!(labels.len(), 1);
        assert_eq!(
            labels[0].rect,
            Rect {
                x: 1_200,
                y: -220,
                width: 20,
                height: 20
            }
        );
        assert_eq!(labels[0].rect.center(), (1_210, -210));

        let converted = window_to_root(
            Rect {
                x: -15,
                y: 25,
                width: 30,
                height: 40,
            },
            (100, 200),
        );
        assert_eq!((converted.x, converted.y), (85, 225));
    }

    /// The example in docs/gnome-dbus.md.
    const FRAME: Rect = Rect {
        x: 126,
        y: 123,
        width: 800,
        height: 600,
    };
    const SHADOWED: Surface = Surface {
        buffer: Rect {
            x: 100,
            y: 100,
            width: 852,
            height: 652,
        },
        scale: 1.0,
    };

    fn button(x: i32, y: i32) -> Rect {
        Rect {
            x,
            y,
            width: 80,
            height: 30,
        }
    }

    #[test]
    fn surfaces_with_and_without_the_shadow_give_the_same_place() {
        let frame = SHADOWED.origin(FRAME, 800, 600).unwrap();
        let buffer = SHADOWED.origin(FRAME, 852, 652).unwrap();
        assert_eq!((frame, buffer), ((126, 123), (100, 100)));
        assert_eq!(
            SHADOWED.to_desktop(frame, button(24, 380)),
            button(150, 503)
        );
        assert_eq!(
            SHADOWED.to_desktop(buffer, button(50, 403)),
            button(150, 503)
        );
        assert_eq!(SHADOWED.origin(FRAME, 802, 598), Some((126, 123)));
        assert_eq!(SHADOWED.origin(FRAME, 803, 600), None);
    }

    #[test]
    fn surface_coordinates_are_scaled_and_rounded_once() {
        let surface = Surface {
            scale: 1.5,
            ..SHADOWED
        };
        assert_eq!(surface.origin(FRAME, 533, 400), Some((126, 123)));
        assert_eq!(
            surface.to_desktop((-10, 20), button(3, 5)),
            Rect {
                x: -6,
                y: 28,
                width: 120,
                height: 45,
            }
        );
        let absurd = surface.to_desktop((0, 0), button(i32::MIN, i32::MAX));
        assert_eq!((absurd.x, absurd.y), (i32::MIN, i32::MAX));
    }
}
