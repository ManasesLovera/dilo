//! Pure geometry for the three-stage numbered zoom grid.

use super::{Label, Rect, Target};

pub const GRID_LEVELS: [(u32, u32); 3] = [(8, 6), (4, 3), (3, 3)];

/// Split an area into row-major numbered cells for stage 0, 1 or 2.
pub fn cells(area: Rect, level: u8) -> Vec<Label> {
    if area.width == 0 || area.height == 0 {
        return Vec::new();
    }
    let (columns, rows) = GRID_LEVELS[level.min(2) as usize];
    let mut labels = Vec::with_capacity((columns * rows) as usize);
    for row in 0..rows {
        let y0 = (row as u64 * area.height as u64 / rows as u64) as u32;
        let y1 = ((row + 1) as u64 * area.height as u64 / rows as u64) as u32;
        for column in 0..columns {
            let x0 = (column as u64 * area.width as u64 / columns as u64) as u32;
            let x1 = ((column + 1) as u64 * area.width as u64 / columns as u64) as u32;
            labels.push(Label {
                number: row * columns + column + 1,
                rect: Rect {
                    x: area.x.saturating_add_unsigned(x0),
                    y: area.y.saturating_add_unsigned(y0),
                    width: x1 - x0,
                    height: y1 - y0,
                },
                target: if level >= 2 {
                    Target::Point
                } else {
                    Target::Zoom { level: level + 1 }
                },
            });
        }
    }
    labels
}

/// Find the numbered cell covering a root-window coordinate.
pub fn cell_at(area: Rect, level: u8, x: i32, y: i32) -> Option<u32> {
    if area.width == 0
        || area.height == 0
        || x < area.x
        || y < area.y
        || x >= area.x.saturating_add_unsigned(area.width)
        || y >= area.y.saturating_add_unsigned(area.height)
    {
        return None;
    }
    let (columns, rows) = GRID_LEVELS[level.min(2) as usize];
    let column = ((x - area.x) as u64 * columns as u64 / area.width as u64) as u32;
    let row = ((y - area.y) as u64 * rows as u64 / area.height as u64) as u32;
    Some(row * columns + column + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_tiles_negative_origins_and_second_monitor_without_gaps() {
        let area = Rect {
            x: -1920,
            y: 120,
            width: 1920,
            height: 1080,
        };
        for (level, (cols, rows)) in GRID_LEVELS.into_iter().enumerate() {
            let labels = cells(area, level as u8);
            assert_eq!(labels.len(), (cols * rows) as usize);
            assert_eq!(labels[0].rect.x, area.x);
            assert_eq!(labels[0].rect.y, area.y);
            assert_eq!(
                labels.last().unwrap().rect.x + labels.last().unwrap().rect.width as i32,
                area.x + area.width as i32
            );
            assert_eq!(
                labels.last().unwrap().rect.y + labels.last().unwrap().rect.height as i32,
                area.y + area.height as i32
            );
            let total_area: u64 = labels
                .iter()
                .map(|l| l.rect.width as u64 * l.rect.height as u64)
                .sum();
            assert_eq!(total_area, area.width as u64 * area.height as u64);
        }
    }

    #[test]
    fn empty_area_returns_no_cells() {
        assert!(
            cells(
                Rect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 1080
                },
                0
            )
            .is_empty()
        );
        assert_eq!(
            cell_at(
                Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 0
                },
                0,
                10,
                0
            ),
            None
        );
    }

    #[test]
    fn twenty_pixel_targets_fit_in_three_steps_on_two_monitors() {
        for area in [
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Rect {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Rect {
                x: -1920,
                y: 100,
                width: 1920,
                height: 1080,
            },
        ] {
            for ty in (0..1080).step_by(20) {
                for tx in (0..1920).step_by(20) {
                    let (x, y) = (area.x + tx + 10, area.y + ty + 10);
                    let mut selected = area;
                    for level in 0..3 {
                        let n = cell_at(selected, level, x, y).unwrap();
                        let label = cells(selected, level)
                            .into_iter()
                            .find(|c| c.number == n)
                            .unwrap();
                        if level < 2 {
                            assert_eq!(label.target, Target::Zoom { level: level + 1 });
                        } else {
                            assert_eq!(label.target, Target::Point);
                        }
                        selected = label.rect;
                    }
                    let (cx, cy) = selected.center();
                    assert!(cx >= area.x + tx && cx < area.x + tx + 20);
                    assert!(cy >= area.y + ty && cy < area.y + ty + 20);
                }
            }
        }
    }
}
