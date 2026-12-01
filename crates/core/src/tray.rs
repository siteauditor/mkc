//! The tray icon's picture: two screens on a rounded tile, whose colour and marks show mkc's
//! state. Each state differs in shape too, not only in colour, so that it reads at a glance
//! whatever colours one sees. It is drawn in code, at whatever size the tray asks for, so the
//! executable carries no image files and the strokes stay even at every scale.

/// An item picked in the tray icon's menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// Open the settings window.
    Settings,
    /// Keep the pointer on this screen, or let it cross again.
    ToggleLock,
    /// Stop mkc.
    Quit,
}

/// What the tray shows at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    /// No peer is connected: the screens stand apart.
    Alone,
    /// Peers are connected, and the pointer is here: a link joins the screens.
    Connected,
    /// The pointer is on another machine, or another machine's pointer is here: an arrow
    /// crosses between the screens.
    Away,
    /// mkc is starting, perhaps waiting for the desktop's permission: three dots.
    Starting,
    /// mkc does not work: an exclamation mark.
    Problem,
}

impl Tone {
    /// The tile's colour, as RGB: each dark enough for white marks to stand out on it.
    pub fn color(self) -> [u8; 3] {
        match self {
            Tone::Alone | Tone::Starting => [97, 97, 97],
            Tone::Connected => [27, 110, 60],
            Tone::Away => [38, 94, 186],
            Tone::Problem => [179, 92, 0],
        }
    }
}

/// A shape on the 16 by 16 grid the icon is designed on.
#[derive(Clone, Copy)]
enum Shape {
    /// A rectangle from (x0, y0) to (x1, y1).
    Rect(f32, f32, f32, f32),
    /// A rectangle with corners rounded by `r`.
    Rounded(f32, f32, f32, f32, f32),
    /// A triangle pointing right, from the base at x0, between y0 and y1, to its tip at x1.
    Arrow(f32, f32, f32, f32),
}

impl Shape {
    fn contains(self, x: f32, y: f32) -> bool {
        match self {
            Shape::Rect(x0, y0, x1, y1) => x >= x0 && x < x1 && y >= y0 && y < y1,
            Shape::Rounded(x0, y0, x1, y1, r) => {
                if !(x >= x0 && x < x1 && y >= y0 && y < y1) {
                    return false;
                }
                // A radius of half the width or more leaves a circle's centre line.
                let cx = x.clamp(x0 + r, (x1 - r).max(x0 + r));
                let cy = y.clamp(y0 + r, (y1 - r).max(y0 + r));
                (x - cx).powi(2) + (y - cy).powi(2) <= r * r
            }
            Shape::Arrow(x0, y0, x1, y1) => {
                if x < x0 || x >= x1 {
                    return false;
                }
                let half = (y1 - y0) / 2.0 * (x1 - x) / (x1 - x0);
                let middle = (y0 + y1) / 2.0;
                (y - middle).abs() <= half
            }
        }
    }
}

const WHITE: [u8; 4] = [255, 255, 255, 255];

/// The layers of the picture for `tone`, painted in order.
fn layers(tone: Tone) -> Vec<(Shape, [u8; 4])> {
    let [red, green, blue] = tone.color();
    let tile = [red, green, blue, 255];
    // The screens' glass: the tile, darkened.
    let glass = [red / 2, green / 2, blue / 2, 255];
    let mut layers = vec![(Shape::Rounded(0.0, 0.0, 16.0, 16.0, 3.0), tile)];
    if tone == Tone::Problem {
        layers.push((Shape::Rounded(6.8, 2.5, 9.2, 10.0, 1.0), WHITE));
        layers.push((Shape::Rounded(6.8, 11.2, 9.2, 13.6, 1.2), WHITE));
        return layers;
    }
    for x in [1.5f32, 9.0] {
        // A screen: a white frame round dark glass, on a stand.
        layers.push((Shape::Rounded(x, 3.5, x + 5.5, 10.5, 0.8), WHITE));
        layers.push((Shape::Rect(x + 1.2, 4.7, x + 4.3, 9.3), glass));
        layers.push((Shape::Rect(x + 2.0, 10.5, x + 3.5, 11.8), WHITE));
        layers.push((Shape::Rounded(x + 0.8, 11.8, x + 4.7, 13.0, 0.5), WHITE));
    }
    match tone {
        Tone::Connected => layers.push((Shape::Rect(7.0, 6.3, 9.0, 7.7), WHITE)),
        Tone::Away => {
            layers.push((Shape::Rect(3.2, 6.4, 9.6, 7.6), WHITE));
            layers.push((Shape::Arrow(9.6, 4.9, 12.8, 9.1), WHITE));
        }
        Tone::Starting => {
            for x in [4.6f32, 7.4, 10.2] {
                layers.push((Shape::Rounded(x, 13.8, x + 1.2, 15.0, 0.6), WHITE));
            }
        }
        Tone::Alone | Tone::Problem => {}
    }
    layers
}

/// The icon at `size` pixels square, as a PNG file, for desktops that show apps' icons from
/// files.
pub fn icon_png(tone: Tone, size: u32) -> Vec<u8> {
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, size, size);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    // Writing to memory fails only on a broken encoder, which would be a bug here.
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(&icon_rgba(tone, size));
    }
    file
}

/// Samples per pixel along each axis, for smooth edges.
const SAMPLES: usize = 4;

/// The icon at `size` pixels square, as RGBA rows from the top, with smooth edges.
pub fn icon_rgba(tone: Tone, size: u32) -> Vec<u8> {
    let size = size.max(1) as usize;
    let layers = layers(tone);
    let scale = 16.0 / size as f32;
    let mut pixels = Vec::with_capacity(size * size * 4);
    for py in 0..size {
        for px in 0..size {
            // Average the colour, premultiplied by coverage, over a grid of samples.
            let mut sum = [0f32; 4];
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let x = (px as f32 + (sx as f32 + 0.5) / SAMPLES as f32) * scale;
                    let y = (py as f32 + (sy as f32 + 0.5) / SAMPLES as f32) * scale;
                    let top = layers
                        .iter()
                        .rev()
                        .find(|(shape, _)| shape.contains(x, y))
                        .map(|(_, color)| *color);
                    if let Some([r, g, b, a]) = top {
                        let alpha = f32::from(a) / 255.0;
                        sum[0] += f32::from(r) * alpha;
                        sum[1] += f32::from(g) * alpha;
                        sum[2] += f32::from(b) * alpha;
                        sum[3] += alpha;
                    }
                }
            }
            let count = (SAMPLES * SAMPLES) as f32;
            let alpha = sum[3] / count;
            let channel = |value: f32| {
                if alpha > 0.0 {
                    (value / count / alpha).round().clamp(0.0, 255.0) as u8
                } else {
                    0
                }
            };
            pixels.extend_from_slice(&[
                channel(sum[0]),
                channel(sum[1]),
                channel(sum[2]),
                (alpha * 255.0).round() as u8,
            ]);
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::{Tone, icon_rgba};

    fn pixel(icon: &[u8], size: usize, x: usize, y: usize) -> [u8; 4] {
        icon[(y * size + x) * 4..][..4].try_into().unwrap()
    }

    #[test]
    fn icons_scale_and_take_their_tone() {
        for size in [16, 20, 24, 32, 48] {
            let icon = icon_rgba(Tone::Connected, size);
            assert_eq!(icon.len(), (size * size * 4) as usize);
        }
        let icon = icon_rgba(Tone::Connected, 32);
        // The corner is transparent, the tile carries the tone, and the frames are white.
        assert_eq!(pixel(&icon, 32, 0, 0)[3], 0);
        assert_eq!(pixel(&icon, 32, 16, 2), [27, 110, 60, 255]);
        assert_eq!(pixel(&icon, 32, 3, 12), [255, 255, 255, 255]);
    }

    #[test]
    fn each_state_has_a_shape_of_its_own() {
        // Compared by brightness alone, as without colour: every pair of states differs.
        let shape = |tone| -> Vec<bool> {
            icon_rgba(tone, 32)
                .chunks(4)
                .map(|pixel| pixel[0] > 200 && pixel[1] > 200 && pixel[2] > 200)
                .collect()
        };
        let tones = [
            Tone::Alone,
            Tone::Connected,
            Tone::Away,
            Tone::Starting,
            Tone::Problem,
        ];
        for (i, a) in tones.iter().enumerate() {
            for b in &tones[i + 1..] {
                let differing = shape(*a)
                    .iter()
                    .zip(shape(*b))
                    .filter(|(x, y)| **x != *y)
                    .count();
                assert!(
                    differing >= 8,
                    "{a:?} and {b:?} differ in {differing} pixels"
                );
            }
        }
    }
}
