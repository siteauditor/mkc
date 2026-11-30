//! Monitors in physical pixels, and the outer edges of the desktop they form.

use mkc_core::layout::{Edge, Rect};
use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SetCursorPos,
};
use windows::core::BOOL;

/// A rectangle in physical pixels; `right` and `bottom` are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub fn contains(&self, (x, y): (i32, i32)) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn center(&self) -> (i32, i32) {
        (self.left + self.width() / 2, self.top + self.height() / 2)
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

impl From<RECT> for ScreenRect {
    fn from(rect: RECT) -> Self {
        Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }
}

/// Opts the process into Per-Monitor V2 DPI awareness, so hook coordinates, cursor positions and
/// monitor rectangles all come in physical pixels. It must run before mkc creates any window, and
/// it fails harmlessly when a manifest has already set the awareness.
pub fn use_physical_pixels() {
    // SAFETY: the call takes no pointers.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Every monitor's handle, in enumeration order.
pub fn monitor_handles() -> Vec<HMONITOR> {
    let mut monitors: Vec<HMONITOR> = Vec::new();
    // SAFETY: collect_monitor runs synchronously inside EnumDisplayMonitors, while `monitors` is
    // alive and reachable only through the pointer passed as dwdata.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM(&raw mut monitors as isize),
        )
    };
    monitors
}

unsafe extern "system" fn collect_monitor(
    monitor: HMONITOR,
    _dc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: data carries the pointer to the Vec<HMONITOR> that monitor_handles() handed to
    // EnumDisplayMonitors; it is alive and not otherwise accessed during the enumeration.
    let monitors = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
    monitors.push(monitor);
    true.into()
}

/// Every monitor's rectangle.
pub fn monitors() -> Vec<ScreenRect> {
    monitor_handles()
        .into_iter()
        .filter_map(|monitor| {
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: info is a live MONITORINFO with its size field set.
            unsafe { GetMonitorInfoW(monitor, &mut info) }
                .as_bool()
                .then(|| info.rcMonitor.into())
        })
        .collect()
}

/// The bounding box of all monitors, which `SendInput`'s absolute coordinates span.
pub fn virtual_screen() -> ScreenRect {
    // SAFETY: the calls take no pointers.
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    ScreenRect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

/// Where the cursor is, in physical pixels.
pub fn cursor() -> (i32, i32) {
    let mut point = POINT::default();
    // SAFETY: `point` is a live POINT.
    let _ = unsafe { GetCursorPos(&mut point) };
    (point.x, point.y)
}

impl From<ScreenRect> for Rect {
    fn from(screen: ScreenRect) -> Self {
        Rect::new(
            screen.left,
            screen.top,
            screen.right - screen.left,
            screen.bottom - screen.top,
        )
    }
}

/// Puts the cursor at a point, in physical pixels.
pub fn warp_cursor((x, y): (i32, i32)) -> windows::core::Result<()> {
    // SAFETY: the call takes no pointers.
    unsafe { SetCursorPos(x, y) }
}

/// The outer desktop edge at `point`, if any: the point lies on its monitor's outermost pixel
/// column or row on that side, and no other monitor continues the desktop beyond it. Edges are
/// computed per monitor, because the virtual screen's bounding box has corners no monitor covers.
pub fn outer_edge_at(monitors: &[ScreenRect], point: (i32, i32)) -> Option<Edge> {
    let (x, y) = point;
    let monitor = monitors.iter().find(|monitor| monitor.contains(point))?;
    let continues = |beyond: (i32, i32)| monitors.iter().any(|other| other.contains(beyond));
    [
        (Edge::Right, x == monitor.right - 1, (x + 1, y)),
        (Edge::Left, x == monitor.left, (x - 1, y)),
        (Edge::Top, y == monitor.top, (x, y - 1)),
        (Edge::Bottom, y == monitor.bottom - 1, (x, y + 1)),
    ]
    .into_iter()
    .find(|&(_, on_side, beyond)| on_side && !continues(beyond))
    .map(|(edge, ..)| edge)
}

#[cfg(test)]
mod tests {
    use mkc_core::layout::Edge;

    use super::{ScreenRect, outer_edge_at};

    fn rect(left: i32, top: i32, width: i32, height: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    #[test]
    fn one_monitor_has_four_outer_edges() {
        let monitors = [rect(0, 0, 1920, 1080)];
        assert_eq!(outer_edge_at(&monitors, (1919, 500)), Some(Edge::Right));
        assert_eq!(outer_edge_at(&monitors, (0, 500)), Some(Edge::Left));
        assert_eq!(outer_edge_at(&monitors, (900, 0)), Some(Edge::Top));
        assert_eq!(outer_edge_at(&monitors, (900, 1079)), Some(Edge::Bottom));
        assert_eq!(outer_edge_at(&monitors, (900, 500)), None);
    }

    #[test]
    fn edges_shared_by_monitors_are_not_outer() {
        // A 1366x768 monitor left of a taller 2560x1080 one, bottom-aligned at 1080.
        let monitors = [rect(0, 312, 1366, 768), rect(1366, 0, 2560, 1080)];
        assert_eq!(outer_edge_at(&monitors, (1365, 500)), None);
        assert_eq!(outer_edge_at(&monitors, (1366, 500)), None);
        // Above the smaller monitor, the taller one's left edge is outer.
        assert_eq!(outer_edge_at(&monitors, (1366, 100)), Some(Edge::Left));
        assert_eq!(outer_edge_at(&monitors, (3925, 900)), Some(Edge::Right));
    }

    #[test]
    fn rect_center_and_containment() {
        let monitor = rect(-1920, 0, 1920, 1080);
        assert_eq!(monitor.center(), (-960, 540));
        assert!(monitor.contains((-1920, 0)));
        assert!(!monitor.contains((0, 0)));
    }
}
