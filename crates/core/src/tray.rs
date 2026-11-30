//! The tray icon's picture: two screens on a rounded tile whose colour shows mkc's state. It is
//! drawn in code, so that the executable carries no image files.

/// An item picked in the tray icon's menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// Open the settings window.
    Settings,
    /// Stop mkc.
    Quit,
}

/// What the tray shows at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    /// No peer is connected.
    Alone,
    /// Peers are connected, and the pointer is here.
    Connected,
    /// The pointer is on another machine, or another machine's pointer is here.
    Away,
}

impl Tone {
    /// The tile's colour, as RGB.
    pub fn color(self) -> [u8; 3] {
        match self {
            Tone::Alone => [128, 128, 128],
            Tone::Connected => [46, 158, 91],
            Tone::Away => [47, 111, 214],
        }
    }
}

/// The picture at 16 by 16: `.` is transparent, `#` the tile and `W` the white screens.
const GLYPH: [&str; 16] = [
    "..############..",
    ".##############.",
    "################",
    "################",
    "#WWWWWW##WWWWWW#",
    "#W....W##W....W#",
    "#W....W##W....W#",
    "#W....WWWW....W#",
    "#W....W##W....W#",
    "#W....W##W....W#",
    "#WWWWWW##WWWWWW#",
    "###WW######WW###",
    "##WWWW####WWWW##",
    "################",
    ".##############.",
    "..############..",
];

/// The icon at `size` pixels square, as RGBA rows from the top, scaled from 16 by 16 without
/// smoothing so that it stays crisp.
pub fn icon_rgba(tone: Tone, size: u32) -> Vec<u8> {
    let size = size.max(1) as usize;
    let [red, green, blue] = tone.color();
    let mut pixels = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        let row = GLYPH[y * 16 / size].as_bytes();
        for x in 0..size {
            let pixel = match row[x * 16 / size] {
                b'#' => [red, green, blue, 255],
                b'W' => [255, 255, 255, 255],
                _ => [0, 0, 0, 0],
            };
            pixels.extend_from_slice(&pixel);
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::{GLYPH, Tone, icon_rgba};

    #[test]
    fn the_glyph_is_square() {
        assert!(GLYPH.iter().all(|row| row.len() == 16));
    }

    #[test]
    fn icons_scale_and_take_their_tone() {
        let icon = icon_rgba(Tone::Connected, 32);
        assert_eq!(icon.len(), 32 * 32 * 4);
        // The corner is transparent, the tile carries the tone, and the screens are white.
        assert_eq!(&icon[..4], &[0, 0, 0, 0]);
        let pixel = |x: usize, y: usize| &icon[(y * 32 + x) * 4..(y * 32 + x) * 4 + 4];
        assert_eq!(pixel(16, 2), &[46, 158, 91, 255]);
        assert_eq!(pixel(2, 8), &[255, 255, 255, 255]);
        assert_eq!(
            icon_rgba(Tone::Away, 16)[16 * 4 * 2 + 8 * 4..][..4],
            [47, 111, 214, 255]
        );
    }
}
