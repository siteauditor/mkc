//! Pointer barriers along one outer edge of the desktop, for InputCapture.

/// A desktop edge, where the pointer leaves for another machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// A rectangle in the compositor's logical coordinates, as InputCapture describes each monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// A barrier from `(x1, y1)` to `(x2, y2)`, both ends inclusive. It is vertical when the x
/// values match and lies on the line just past the monitor, as the portal specifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

/// The barriers covering `edge` of the desktop: each monitor's edge, minus the stretches where a
/// neighbouring monitor continues the desktop, because compositors reject barriers between
/// monitors.
pub fn edge_segments(zones: &[Rect], edge: Edge) -> Vec<Segment> {
    let mut segments = Vec::new();
    for zone in zones {
        // The edge's line, the zone's span along it, and whether a monitor borders that line.
        let (line, start, end) = match edge {
            Edge::Left => (zone.x, zone.y, zone.y + zone.height),
            Edge::Right => (zone.x + zone.width, zone.y, zone.y + zone.height),
            Edge::Top => (zone.y, zone.x, zone.x + zone.width),
            Edge::Bottom => (zone.y + zone.height, zone.x, zone.x + zone.width),
        };
        let neighbours = zones.iter().filter_map(|other| {
            let borders = match edge {
                Edge::Left => other.x + other.width == line,
                Edge::Right => other.x == line,
                Edge::Top => other.y + other.height == line,
                Edge::Bottom => other.y == line,
            };
            borders.then_some(match edge {
                Edge::Left | Edge::Right => (other.y, other.y + other.height),
                Edge::Top | Edge::Bottom => (other.x, other.x + other.width),
            })
        });
        for (from, to) in subtract((start, end), neighbours) {
            let last = to - 1;
            segments.push(match edge {
                Edge::Left | Edge::Right => Segment {
                    x1: line,
                    y1: from,
                    x2: line,
                    y2: last,
                },
                Edge::Top | Edge::Bottom => Segment {
                    x1: from,
                    y1: line,
                    x2: last,
                    y2: line,
                },
            });
        }
    }
    segments
}

/// The parts of the half-open interval `span` that none of `cuts` covers.
fn subtract(span: (i32, i32), cuts: impl Iterator<Item = (i32, i32)>) -> Vec<(i32, i32)> {
    let mut remaining = vec![span];
    for (cut_from, cut_to) in cuts {
        remaining = remaining
            .into_iter()
            .flat_map(|(from, to)| {
                [(from, to.min(cut_from)), (from.max(cut_to), to)]
                    .into_iter()
                    .filter(|(a, b)| a < b)
            })
            .collect();
    }
    remaining
}

#[cfg(test)]
mod tests {
    use super::{Edge, Rect, Segment, edge_segments};

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn segment(x1: i32, y1: i32, x2: i32, y2: i32) -> Segment {
        Segment { x1, y1, x2, y2 }
    }

    #[test]
    fn one_monitor_has_four_outer_edges() {
        let zones = [rect(0, 0, 1920, 1080)];
        assert_eq!(edge_segments(&zones, Edge::Left), [segment(0, 0, 0, 1079)]);
        assert_eq!(
            edge_segments(&zones, Edge::Right),
            [segment(1920, 0, 1920, 1079)]
        );
        assert_eq!(edge_segments(&zones, Edge::Top), [segment(0, 0, 1919, 0)]);
        assert_eq!(
            edge_segments(&zones, Edge::Bottom),
            [segment(0, 1080, 1919, 1080)]
        );
    }

    #[test]
    fn edges_between_monitors_are_left_out() {
        // A 1080p monitor beside a taller 1440p one, top-aligned.
        let zones = [rect(0, 0, 1920, 1080), rect(1920, 0, 2560, 1440)];
        assert_eq!(
            edge_segments(&zones, Edge::Right),
            [segment(4480, 0, 4480, 1439)]
        );
        // The taller monitor's left edge is outer only below the smaller one.
        assert_eq!(
            edge_segments(&zones, Edge::Left),
            [segment(0, 0, 0, 1079), segment(1920, 1080, 1920, 1439)]
        );
    }

    #[test]
    fn stacked_monitors_keep_only_the_outer_top_and_bottom() {
        let zones = [rect(0, 0, 1920, 1080), rect(0, 1080, 1920, 1080)];
        assert_eq!(edge_segments(&zones, Edge::Top), [segment(0, 0, 1919, 0)]);
        assert_eq!(
            edge_segments(&zones, Edge::Bottom),
            [segment(0, 2160, 1919, 2160)]
        );
    }
}
