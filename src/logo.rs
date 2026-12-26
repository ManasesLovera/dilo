//! Dilo's pixel art logo map, shared by the tray icon and the floating widget.
//!
//! `assets/logo/logo.map` is a 32 by 32 grid of symbols. This module expands it at
//! compile time to ARGB32 network-order bytes, which is what the tray icon expects.

/// Side of the square logo in logical pixels.
pub const SIZE: usize = 32;

/// Source of the logo: the exact pixel art grid, embedded at build time.
pub const MAP: &str = include_str!("../assets/logo/logo.map");

/// Converts one symbol of `assets/logo/logo.map` to ARGB32 bytes.
pub const fn symbol_argb(symbol: u8) -> [u8; 4] {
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
pub const fn parse_logo(map: &[u8]) -> [u8; SIZE * SIZE * 4] {
    let mut pixels = [0u8; SIZE * SIZE * 4];
    let mut column = 0;
    let mut row = 0;
    let mut i = 0;
    while i < map.len() {
        let symbol = map[i];
        if symbol == b'\n' {
            assert!(column == SIZE, "logo.map rows must be 32 pixels wide");
            column = 0;
            row += 1;
        } else {
            assert!(row < SIZE, "logo.map must have 32 rows");
            assert!(column < SIZE, "logo.map rows must be 32 pixels wide");
            let argb = symbol_argb(symbol);
            let offset = (row * SIZE + column) * 4;
            pixels[offset] = argb[0];
            pixels[offset + 1] = argb[1];
            pixels[offset + 2] = argb[2];
            pixels[offset + 3] = argb[3];
            column += 1;
        }
        i += 1;
    }
    assert!(row == SIZE && column == 0, "logo.map must have 32 rows");
    pixels
}

/// The decoded logo in ARGB32 network byte order (alpha, red, green, blue).
pub const PIXELS: [u8; SIZE * SIZE * 4] = parse_logo(MAP.as_bytes());

/// One logical pixel in ARGB32 network byte order, or `None` outside the map.
pub fn pixel_argb(x: usize, y: usize) -> Option<[u8; 4]> {
    if x >= SIZE || y >= SIZE {
        return None;
    }
    let offset = (y * SIZE + x) * 4;
    Some([
        PIXELS[offset],
        PIXELS[offset + 1],
        PIXELS[offset + 2],
        PIXELS[offset + 3],
    ])
}

/// One logical pixel as non-premultiplied RGBA, or `None` outside the map.
pub fn pixel_rgba(x: usize, y: usize) -> Option<[u8; 4]> {
    pixel_argb(x, y).map(|[a, r, g, b]| [r, g, b, a])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_is_fully_decoded_and_transparent_where_empty() {
        let rows: Vec<&str> = MAP.lines().collect();
        assert_eq!(rows.len(), SIZE);
        for (y, row) in rows.iter().enumerate() {
            assert_eq!(row.len(), SIZE, "row {y}");
            for (x, symbol) in row.bytes().enumerate() {
                let [r, g, b, a] = pixel_rgba(x, y).expect("inside the map");
                if symbol == b'.' {
                    assert_eq!([r, g, b, a], [0, 0, 0, 0], "({x}, {y})");
                } else {
                    assert_eq!(a, 0xFF, "({x}, {y})");
                    assert_eq!(
                        symbol_argb(symbol),
                        [a, r, g, b],
                        "({x}, {y}) symbol {:?}",
                        symbol as char
                    );
                }
            }
        }
        assert_eq!(pixel_rgba(SIZE, 0), None);
    }
}
