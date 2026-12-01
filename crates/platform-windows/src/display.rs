//! Monitors and the cursor, in physical pixels.

use mkc_core::layout::Rect;
use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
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

/// The scale Windows gives `monitor`: 1.0 at 96 DPI, 1.5 at 150 %.
fn scale_of(monitor: HMONITOR) -> f64 {
    let (mut x, mut y) = (0u32, 0u32);
    // SAFETY: the monitor handle is Windows' own; `x` and `y` are written.
    let read = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut x, &raw mut y) };
    if read.is_ok() && x > 0 {
        f64::from(x) / 96.0
    } else {
        1.0
    }
}

/// The scale of the monitor at, or nearest, `point`: a pixel there is this many of a 96-DPI
/// screen's, so that a pointer moves as far by eye on screens of different scales.
pub fn scale_at((x, y): (i32, i32)) -> f64 {
    // SAFETY: the call takes no pointers.
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    scale_of(monitor)
}

/// Every monitor's rectangle and scale.
pub fn monitors_scaled() -> Vec<(ScreenRect, f64)> {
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
                .then(|| (info.rcMonitor.into(), scale_of(monitor)))
        })
        .collect()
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

#[cfg(test)]
mod tests {
    #[test]
    fn every_monitor_has_a_scale() {
        for (_, scale) in super::monitors_scaled() {
            assert!((0.5..=5.0).contains(&scale), "{scale}");
        }
        let scale = super::scale_at((0, 0));
        assert!((0.5..=5.0).contains(&scale), "{scale}");
    }

    use mkc_core::layout::Rect;

    use super::ScreenRect;

    fn rect(left: i32, top: i32, width: i32, height: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    #[test]
    fn rect_center_and_containment() {
        let monitor = rect(-1920, 0, 1920, 1080);
        assert_eq!(monitor.center(), (-960, 540));
        assert!(monitor.contains((-1920, 0)));
        assert!(!monitor.contains((0, 0)));
        assert_eq!(Rect::from(monitor), Rect::new(-1920, 0, 1920, 1080));
    }
}
