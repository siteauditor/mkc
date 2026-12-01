//! Where the layout canvas draws things: this machine's monitors to scale in the middle, and each
//! paired machine as a tile beyond the edge that leads to it, sized like its own desktop at the
//! same scale when its monitors are known.

use mkc_core::layout::Edge;
use mkc_proto::message::Monitor;

/// The canvas the layout fills, in logical pixels.
pub const CANVAS: (f32, f32) = (560.0, 280.0);
/// The space between this machine's desktop and a tile.
const GAP: f32 = 14.0;
/// The smallest tile that still shows a name and whether it is connected.
const MIN_TILE: (f32, f32) = (140.0, 48.0);
/// A tile's size when the machine's monitors are not known: 16:10.
const DEFAULT_TILE: (f32, f32) = (136.0, 85.0);

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    fn center(&self) -> (f32, f32) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
}

/// Everything on the canvas.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Placed {
    /// This machine's monitors, scaled, each with its size as a label.
    pub screens: Vec<(Rect, String)>,
    /// The box around them.
    pub desk: Rect,
    /// Each paired machine's tile, by name.
    pub tiles: Vec<(String, Rect)>,
}

/// A desktop's bounding box, in its own pixels.
fn bounds(monitors: &[Monitor]) -> Option<(f32, f32, f32, f32)> {
    let left = monitors.iter().map(|m| m.x).min()?;
    let top = monitors.iter().map(|m| m.y).min()?;
    let right = monitors.iter().map(|m| m.x + m.width as i32).max()?;
    let bottom = monitors.iter().map(|m| m.y + m.height as i32).max()?;
    (right > left && bottom > top).then_some((
        left as f32,
        top as f32,
        (right - left) as f32,
        (bottom - top) as f32,
    ))
}

/// Shrinks (`width`, `height`) to fit within (`max_width`, `max_height`), keeping its shape,
/// but never below the size that still shows a name.
fn fit((width, height): (f32, f32), (max_width, max_height): (f32, f32)) -> (f32, f32) {
    let shrink = (max_width / width).min(max_height / height).min(1.0);
    (
        (width * shrink).max(MIN_TILE.0),
        (height * shrink).max(MIN_TILE.1),
    )
}

/// Lays out `here`, this machine's monitors, with each of `peers` (name, edge and monitors)
/// beyond its edge, on a canvas of `size`.
pub fn place(here: &[Monitor], peers: &[(String, Edge, Vec<Monitor>)], size: (f32, f32)) -> Placed {
    let (left, top, width, height) = bounds(here).unwrap_or((0.0, 0.0, 1920.0, 1080.0));
    // The desktop takes the middle, leaving room for a tile on every side.
    let room = (
        (size.0 - 2.0 * (MIN_TILE.0 + GAP + 6.0)).max(size.0 * 0.2),
        (size.1 - 2.0 * (MIN_TILE.1 + GAP + 6.0)).max(size.1 * 0.2),
    );
    let scale = (size.0 * 0.5 / width)
        .min(size.1 * 0.46 / height)
        .min(room.0 / width)
        .min(room.1 / height);
    let desk = Rect {
        x: (size.0 - width * scale) / 2.0,
        y: (size.1 - height * scale) / 2.0,
        width: width * scale,
        height: height * scale,
    };
    let screens = here
        .iter()
        .map(|monitor| {
            let rect = Rect {
                x: desk.x + (monitor.x as f32 - left) * scale,
                y: desk.y + (monitor.y as f32 - top) * scale,
                width: monitor.width as f32 * scale,
                height: monitor.height as f32 * scale,
            };
            (rect, format!("{}×{}", monitor.width, monitor.height))
        })
        .collect();
    let tiles = peers
        .iter()
        .map(|(name, edge, monitors)| {
            let wanted = bounds(monitors).map_or(DEFAULT_TILE, |(_, _, width, height)| {
                (width * scale, height * scale)
            });
            let rect = match edge {
                Edge::Left | Edge::Right => {
                    let (width, height) = fit(wanted, (desk.x - GAP - 6.0, size.1 - 12.0));
                    let x = match edge {
                        Edge::Left => desk.x - GAP - width,
                        _ => desk.x + desk.width + GAP,
                    };
                    Rect {
                        x,
                        y: desk.y + (desk.height - height) / 2.0,
                        width,
                        height,
                    }
                }
                Edge::Top | Edge::Bottom => {
                    let (width, height) = fit(wanted, (size.0 - 12.0, desk.y - GAP - 6.0));
                    let y = match edge {
                        Edge::Top => desk.y - GAP - height,
                        _ => desk.y + desk.height + GAP,
                    };
                    Rect {
                        x: desk.x + (desk.width - width) / 2.0,
                        y,
                        width,
                        height,
                    }
                }
            };
            (name.clone(), rect)
        })
        .collect();
    Placed {
        screens,
        desk,
        tiles,
    }
}

/// The edge of `desk` that a tile dropped with its centre at `point` belongs to. The desktop's
/// own corners split the regions, so a wide desktop has wide top and bottom regions.
pub fn edge_at(desk: Rect, point: (f32, f32)) -> Edge {
    let (center_x, center_y) = desk.center();
    let across = (point.0 - center_x) / (desk.width / 2.0).max(1.0);
    let down = (point.1 - center_y) / (desk.height / 2.0).max(1.0);
    if across.abs() >= down.abs() {
        if across < 0.0 {
            Edge::Left
        } else {
            Edge::Right
        }
    } else if down < 0.0 {
        Edge::Top
    } else {
        Edge::Bottom
    }
}

#[cfg(test)]
mod tests {
    use mkc_core::layout::Edge;
    use mkc_proto::message::Monitor;

    use super::{CANVAS, edge_at, place};

    fn monitor(x: i32, y: i32, width: u32, height: u32) -> Monitor {
        Monitor {
            x,
            y,
            width,
            height,
            scale: 1.0,
        }
    }

    /// The Linux test machine: a small monitor beside a wide one, lower down.
    fn linux() -> Vec<Monitor> {
        vec![monitor(0, 312, 1366, 768), monitor(1366, 0, 2560, 1080)]
    }

    #[test]
    fn the_desktop_is_drawn_to_scale_in_the_middle() {
        let placed = place(&linux(), &[], CANVAS);
        let desk = placed.desk;
        assert!((desk.x + desk.width / 2.0 - CANVAS.0 / 2.0).abs() < 0.01);
        assert!((desk.y + desk.height / 2.0 - CANVAS.1 / 2.0).abs() < 0.01);
        // 3926 by 1080 pixels keeps its shape.
        assert!((desk.width / desk.height - 3926.0 / 1080.0).abs() < 0.01);
        let (small, wide) = (placed.screens[0].0, placed.screens[1].0);
        assert!((wide.width / small.width - 2560.0 / 1366.0).abs() < 0.01);
        assert!(small.y > wide.y);
        assert_eq!(placed.screens[1].1, "2560×1080");
    }

    #[test]
    fn tiles_sit_beyond_their_edges_and_stay_on_the_canvas() {
        let windows = vec![monitor(0, 0, 1920, 1080)];
        let peers = vec![
            ("windows".to_owned(), Edge::Right, windows),
            ("laptop".to_owned(), Edge::Top, Vec::new()),
            ("tablet".to_owned(), Edge::Left, Vec::new()),
            ("tv".to_owned(), Edge::Bottom, Vec::new()),
        ];
        let placed = place(&linux(), &peers, CANVAS);
        let desk = placed.desk;
        for (name, tile) in &placed.tiles {
            assert!(tile.x >= 0.0 && tile.y >= 0.0, "{name}: {tile:?}");
            assert!(tile.x + tile.width <= CANVAS.0, "{name}: {tile:?}");
            assert!(tile.y + tile.height <= CANVAS.1, "{name}: {tile:?}");
        }
        let tile = |name: &str| placed.tiles.iter().find(|(n, _)| n == name).unwrap().1;
        assert!(tile("windows").x > desk.x + desk.width);
        assert!(tile("tablet").x + tile("tablet").width < desk.x);
        assert!(tile("laptop").y + tile("laptop").height < desk.y);
        assert!(tile("tv").y > desk.y + desk.height);
        // Each tile, dropped where it is, belongs to its own edge.
        for (name, edge) in [
            ("windows", Edge::Right),
            ("laptop", Edge::Top),
            ("tablet", Edge::Left),
            ("tv", Edge::Bottom),
        ] {
            let rect = tile(name);
            let center = (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
            assert_eq!(edge_at(desk, center), edge, "{name}");
        }
    }

    #[test]
    fn a_dropped_tile_takes_the_nearest_edge() {
        let desk = place(&linux(), &[], CANVAS).desk;
        let (left, right) = (desk.x, desk.x + desk.width);
        let (top, bottom) = (desk.y, desk.y + desk.height);
        let middle = (desk.y + desk.height / 2.0, desk.x + desk.width / 2.0);
        assert_eq!(edge_at(desk, (left - 30.0, middle.0)), Edge::Left);
        assert_eq!(edge_at(desk, (right + 30.0, middle.0)), Edge::Right);
        assert_eq!(edge_at(desk, (middle.1, top - 20.0)), Edge::Top);
        assert_eq!(edge_at(desk, (middle.1, bottom + 20.0)), Edge::Bottom);
    }
}
