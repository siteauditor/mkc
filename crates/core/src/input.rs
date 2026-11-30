//! The platform-neutral input model: what capture backends produce and injection backends
//! consume.
//!
//! Keys travel by physical position ([`HidUsage`]), pointer motion as relative deltas in logical
//! pixels, and wheels in 120ths of a detent, the unit that Windows' `WHEEL_DELTA` and Linux's
//! high-resolution wheel events share.

use mkc_proto::HidUsage;

/// One input event, as captured on the sending machine and injected on the receiving one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    /// Relative pointer motion in logical pixels.
    PointerMotion { dx: f64, dy: f64 },
    /// A pointer button changed state.
    Button {
        button: PointerButton,
        pressed: bool,
    },
    /// Wheel motion in 120ths of a detent; positive `y` scrolls down and positive `x` right.
    ScrollDiscrete { x120: i32, y120: i32 },
    /// Smooth scrolling in logical pixels, as touchpads produce.
    ScrollSmooth { dx: f64, dy: f64 },
    /// Smooth scrolling stopped on the flagged axes, which may start kinetic scrolling.
    ScrollStop { x: bool, y: bool },
    /// A key changed state.
    Key { key: HidUsage, pressed: bool },
}

/// A pointer button, named by role rather than by any one OS's numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    /// The thumb button that navigates back (X1 on Windows).
    Back,
    /// The thumb button that navigates forward (X2 on Windows).
    Forward,
    /// A further button, by its HID Button-page number, from 6 upward.
    Other(u16),
}
