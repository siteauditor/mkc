//! The geometry of one machine's desktop: its monitors, the outer stretches of each edge where
//! the pointer can leave for another machine, where along an edge a crossing happens, and when
//! motion pushes the pointer past an edge.
//!
//! Each machine maps crossings onto its own monitors: a crossing travels as an edge and a
//! fraction along it, so neither side needs the other's geometry, resolution or scale.

pub use mkc_proto::Edge;

/// A monitor's area in its desktop's coordinates, in pixels. The right and bottom sides are
/// exclusive: a 1920-pixel-wide monitor at x = 0 holds columns 0 to 1919.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> i32 {
        self.x + self.width
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.height
    }

    /// The monitor's middle pixel.
    pub fn center(&self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }

    /// Whether the point lies on this monitor.
    pub fn contains(&self, (x, y): (f64, f64)) -> bool {
        x >= f64::from(self.x)
            && x < f64::from(self.right())
            && y >= f64::from(self.y)
            && y < f64::from(self.bottom())
    }

    fn contains_pixel(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// The point of this monitor nearest `point`.
    fn clamp(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (
            x.clamp(f64::from(self.x), f64::from(self.right() - 1)),
            y.clamp(f64::from(self.y), f64::from(self.bottom() - 1)),
        )
    }

    fn distance_squared(&self, point: (f64, f64)) -> f64 {
        let (x, y) = self.clamp(point);
        (x - point.0).powi(2) + (y - point.1).powi(2)
    }
}

/// A stretch of a desktop's outer edge: in the pixel column (left and right edges) or row (top
/// and bottom) `line`, from `start` to `end`, exclusive, along the edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stretch {
    pub line: i32,
    pub start: i32,
    pub end: i32,
}

/// Where motion took the pointer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Travel {
    /// To this point on the desktop.
    Moved((f64, f64)),
    /// Against the outer `edge`, at this point on it: the motion would have left the desktop.
    Exited { edge: Edge, at: (f64, f64) },
}

/// One machine's desktop: the monitors the pointer can be on.
#[derive(Debug, Clone, PartialEq)]
pub struct Desktop {
    monitors: Vec<Rect>,
}

impl Desktop {
    /// A desktop of the given monitors; `None` if none has an area.
    pub fn new(monitors: impl IntoIterator<Item = Rect>) -> Option<Self> {
        let monitors: Vec<Rect> = monitors
            .into_iter()
            .filter(|monitor| monitor.width > 0 && monitor.height > 0)
            .collect();
        (!monitors.is_empty()).then_some(Self { monitors })
    }

    pub fn monitors(&self) -> &[Rect] {
        &self.monitors
    }

    /// The outer stretches of `edge`: the parts of monitors' sides with no monitor beyond them.
    pub fn stretches(&self, edge: Edge) -> Vec<Stretch> {
        let mut stretches = Vec::new();
        for monitor in &self.monitors {
            let (line, beyond, start, end) = match edge {
                Edge::Left => (monitor.x, monitor.x - 1, monitor.y, monitor.bottom()),
                Edge::Right => (
                    monitor.right() - 1,
                    monitor.right(),
                    monitor.y,
                    monitor.bottom(),
                ),
                Edge::Top => (monitor.y, monitor.y - 1, monitor.x, monitor.right()),
                Edge::Bottom => (
                    monitor.bottom() - 1,
                    monitor.bottom(),
                    monitor.x,
                    monitor.right(),
                ),
            };
            let mut open = vec![(start, end)];
            for other in &self.monitors {
                let (covers_line, cover_start, cover_end) = match edge {
                    Edge::Left | Edge::Right => (
                        beyond >= other.x && beyond < other.right(),
                        other.y,
                        other.bottom(),
                    ),
                    Edge::Top | Edge::Bottom => (
                        beyond >= other.y && beyond < other.bottom(),
                        other.x,
                        other.right(),
                    ),
                };
                if covers_line {
                    open = subtract(&open, cover_start, cover_end);
                }
            }
            stretches.extend(
                open.into_iter()
                    .map(|(start, end)| Stretch { line, start, end }),
            );
        }
        stretches.sort_by_key(|stretch| (stretch.start, stretch.line));
        stretches
    }

    /// Where `point`, on or beside `edge`, lies along the edge's outer stretches: 0 at their top
    /// or left end, 1 at the other.
    pub fn fraction_along(&self, edge: Edge, point: (f64, f64)) -> f32 {
        let Some((low, high)) = span(&self.stretches(edge)) else {
            return 0.5;
        };
        let along = match edge {
            Edge::Left | Edge::Right => point.1,
            Edge::Top | Edge::Bottom => point.0,
        };
        let length = f64::from(high - low);
        (((along - f64::from(low)) / length).clamp(0.0, 1.0)) as f32
    }

    /// The pixel on `edge` at `fraction` along it, on the outer stretch nearest that point.
    pub fn point_on(&self, edge: Edge, fraction: f32) -> (i32, i32) {
        let stretches = self.stretches(edge);
        let Some((low, high)) = span(&stretches) else {
            // Unreachable for a desktop with monitors, whose extreme sides are always outer.
            let monitor = self.monitors[0];
            return (monitor.x, monitor.y);
        };
        let fraction = f64::from(fraction).clamp(0.0, 1.0);
        let along = (f64::from(low) + fraction * f64::from(high - low)).floor() as i32;
        let along = along.clamp(low, high - 1);
        let nearest = stretches
            .iter()
            .min_by_key(|stretch| {
                if along < stretch.start {
                    stretch.start - along
                } else if along >= stretch.end {
                    along - (stretch.end - 1)
                } else {
                    0
                }
            })
            .copied()
            .unwrap_or(stretches[0]);
        let along = along.clamp(nearest.start, nearest.end - 1);
        match edge {
            Edge::Left | Edge::Right => (nearest.line, along),
            Edge::Top | Edge::Bottom => (along, nearest.line),
        }
    }

    /// Moves the pointer from `from` by `(dx, dy)`. Motion that would leave the desktop stops at
    /// the edge of the monitor the pointer was on, and reports the outer edge it pushed against.
    pub fn travel(&self, from: (f64, f64), dx: f64, dy: f64) -> Travel {
        let target = (from.0 + dx, from.1 + dy);
        if self.monitors.iter().any(|monitor| monitor.contains(target)) {
            return Travel::Moved(target);
        }
        let monitor = self.monitor_at(from);
        let at = monitor.clamp(target);
        let mut overshoots = [
            (Edge::Left, f64::from(monitor.x) - target.0),
            (Edge::Right, target.0 - f64::from(monitor.right() - 1)),
            (Edge::Top, f64::from(monitor.y) - target.1),
            (Edge::Bottom, target.1 - f64::from(monitor.bottom() - 1)),
        ];
        overshoots.sort_by(|a, b| b.1.total_cmp(&a.1));
        let pixel = (at.0.floor() as i32, at.1.floor() as i32);
        for (edge, overshoot) in overshoots {
            if overshoot > 0.0 && self.is_outer(edge, pixel) {
                return Travel::Exited { edge, at };
            }
        }
        Travel::Moved(at)
    }

    /// The monitor holding `point`, or the nearest one.
    pub fn monitor_at(&self, point: (f64, f64)) -> Rect {
        self.monitors
            .iter()
            .find(|monitor| monitor.contains(point))
            .or_else(|| {
                self.monitors.iter().min_by(|a, b| {
                    a.distance_squared(point)
                        .total_cmp(&b.distance_squared(point))
                })
            })
            .copied()
            .unwrap_or(self.monitors[0])
    }

    /// Whether the pixel beyond `pixel` on `edge`'s side lies on no monitor.
    fn is_outer(&self, edge: Edge, (x, y): (i32, i32)) -> bool {
        let (bx, by) = match edge {
            Edge::Left => (x - 1, y),
            Edge::Right => (x + 1, y),
            Edge::Top => (x, y - 1),
            Edge::Bottom => (x, y + 1),
        };
        !self
            .monitors
            .iter()
            .any(|monitor| monitor.contains_pixel(bx, by))
    }
}

/// The pixel one step from `point` away from `edge`, into the desktop: where a crossing places
/// the pointer, so that it does not sit on the edge it just came through.
pub fn step_inside((x, y): (i32, i32), edge: Edge) -> (i32, i32) {
    match edge {
        Edge::Left => (x + 1, y),
        Edge::Right => (x - 1, y),
        Edge::Top => (x, y + 1),
        Edge::Bottom => (x, y - 1),
    }
}

/// The range from the first stretch's start to the last one's end.
fn span(stretches: &[Stretch]) -> Option<(i32, i32)> {
    let low = stretches.iter().map(|stretch| stretch.start).min()?;
    let high = stretches.iter().map(|stretch| stretch.end).max()?;
    (high > low).then_some((low, high))
}

/// `ranges` minus `[start, end)`.
fn subtract(ranges: &[(i32, i32)], start: i32, end: i32) -> Vec<(i32, i32)> {
    let mut left = Vec::with_capacity(ranges.len() + 1);
    for &(a, b) in ranges {
        if end <= a || start >= b {
            left.push((a, b));
            continue;
        }
        if start > a {
            left.push((a, start));
        }
        if end < b {
            left.push((end, b));
        }
    }
    left
}

#[cfg(test)]
mod tests {
    use super::{Desktop, Edge, Rect, Stretch, Travel};

    fn one() -> Desktop {
        Desktop::new([Rect::new(0, 0, 1920, 1080)]).unwrap()
    }

    /// The Linux test machine: a 1366×768 monitor whose top sits 312 pixels below that of a
    /// 2560×1080 one to its right.
    fn staggered() -> Desktop {
        Desktop::new([Rect::new(0, 312, 1366, 768), Rect::new(1366, 0, 2560, 1080)]).unwrap()
    }

    #[test]
    fn a_lone_monitor_has_four_whole_edges() {
        let desktop = one();
        assert_eq!(
            desktop.stretches(Edge::Right),
            [Stretch {
                line: 1919,
                start: 0,
                end: 1080
            }]
        );
        assert_eq!(
            desktop.stretches(Edge::Top),
            [Stretch {
                line: 0,
                start: 0,
                end: 1920
            }]
        );
        assert_eq!(desktop.fraction_along(Edge::Right, (1919.0, 540.0)), 0.5);
        assert_eq!(desktop.point_on(Edge::Right, 0.5), (1919, 540));
        assert_eq!(desktop.point_on(Edge::Left, 1.0), (0, 1079));
        assert_eq!(desktop.point_on(Edge::Bottom, 0.0), (0, 1079));
    }

    #[test]
    fn shared_sides_are_not_outer() {
        let desktop =
            Desktop::new([Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 1920, 1080)]).unwrap();
        assert_eq!(
            desktop.stretches(Edge::Right),
            [Stretch {
                line: 3839,
                start: 0,
                end: 1080
            }]
        );
        // Crossing between the two monitors is ordinary motion.
        assert_eq!(
            desktop.travel((1918.0, 500.0), 5.0, 0.0),
            Travel::Moved((1923.0, 500.0))
        );
    }

    #[test]
    fn staggered_monitors_split_an_edge_into_stretches() {
        let desktop = staggered();
        assert_eq!(
            desktop.stretches(Edge::Left),
            [
                Stretch {
                    line: 1366,
                    start: 0,
                    end: 312
                },
                Stretch {
                    line: 0,
                    start: 312,
                    end: 1080
                },
            ]
        );
        // The top edge: the small monitor's top, and the large one's.
        assert_eq!(
            desktop.stretches(Edge::Top),
            [
                Stretch {
                    line: 312,
                    start: 0,
                    end: 1366
                },
                Stretch {
                    line: 0,
                    start: 1366,
                    end: 3926
                },
            ]
        );
        assert_eq!(desktop.point_on(Edge::Left, 0.1), (1366, 108));
        assert_eq!(desktop.point_on(Edge::Left, 0.5), (0, 540));
        assert_eq!(desktop.fraction_along(Edge::Left, (0.0, 540.0)), 0.5);
    }

    #[test]
    fn motion_stops_at_outer_edges_and_reports_them() {
        let desktop = one();
        assert_eq!(
            desktop.travel((1900.0, 500.0), 10.0, 3.0),
            Travel::Moved((1910.0, 503.0))
        );
        assert_eq!(
            desktop.travel((1918.0, 500.0), 5.0, 1.0),
            Travel::Exited {
                edge: Edge::Right,
                at: (1919.0, 501.0)
            }
        );
        // Into a corner, the larger overshoot names the edge.
        assert_eq!(
            desktop.travel((2.0, 2.0), -3.0, -10.0),
            Travel::Exited {
                edge: Edge::Top,
                at: (0.0, 0.0)
            }
        );
    }

    #[test]
    fn motion_into_a_gap_beside_a_monitor_reports_the_outer_side() {
        // From the large monitor's upper part, leftward motion meets its outer left stretch.
        assert_eq!(
            staggered().travel((1400.0, 100.0), -50.0, 0.0),
            Travel::Exited {
                edge: Edge::Left,
                at: (1366.0, 100.0)
            }
        );
        // Lower down, the same motion lands on the small monitor.
        assert_eq!(
            staggered().travel((1400.0, 500.0), -50.0, 0.0),
            Travel::Moved((1350.0, 500.0))
        );
    }

    #[test]
    fn crossings_map_between_differently_sized_desktops() {
        // Leaving the staggered desktop's right edge three quarters down, the pointer enters a
        // lone monitor's left edge three quarters down.
        let fraction = staggered().fraction_along(Edge::Right, (3925.0, 810.0));
        assert_eq!(fraction, 0.75);
        assert_eq!(one().point_on(Edge::Left, fraction), (0, 810));
    }

    #[test]
    fn empty_desktops_are_refused() {
        assert_eq!(Desktop::new([]), None);
        assert_eq!(Desktop::new([Rect::new(0, 0, 0, 1080)]), None);
    }
}
