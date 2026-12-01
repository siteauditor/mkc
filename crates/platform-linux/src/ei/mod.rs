//! libei on the portals' EIS sockets: [`EiSender`] injects input through a RemoteDesktop
//! session, and [`EiReceiver`] receives the input an InputCapture session captures.

mod receiver;
mod sender;
#[cfg(test)]
mod tests;

pub use receiver::{EiReceiver, Received};
pub use reis::event::DeviceCapability;
pub use sender::EiSender;

use mkc_core::input::PointerButton;

// Button codes from linux/input-event-codes.h. libinput and X11 treat BTN_SIDE and BTN_EXTRA as
// the back and forward thumb buttons (X11 buttons 8 and 9).
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;
/// The first code after the mouse button range.
const BTN_JOYSTICK: u32 = 0x120;

/// The evdev code libei uses for a button. Further buttons follow BTN_EXTRA in order, so HID
/// button 6 is BTN_FORWARD (0x115).
pub(crate) fn button_to_evdev(button: PointerButton) -> Option<u32> {
    Some(match button {
        PointerButton::Left => BTN_LEFT,
        PointerButton::Right => BTN_RIGHT,
        PointerButton::Middle => BTN_MIDDLE,
        PointerButton::Back => BTN_SIDE,
        PointerButton::Forward => BTN_EXTRA,
        PointerButton::Other(number) if number >= 6 => {
            let code = BTN_LEFT + u32::from(number) - 1;
            if code >= BTN_JOYSTICK {
                return None;
            }
            code
        }
        PointerButton::Other(_) => return None,
    })
}

pub(crate) fn button_from_evdev(code: u32) -> Option<PointerButton> {
    Some(match code {
        BTN_LEFT => PointerButton::Left,
        BTN_RIGHT => PointerButton::Right,
        BTN_MIDDLE => PointerButton::Middle,
        BTN_SIDE => PointerButton::Back,
        BTN_EXTRA => PointerButton::Forward,
        code if (BTN_EXTRA + 1..BTN_JOYSTICK).contains(&code) => {
            PointerButton::Other((code - BTN_LEFT + 1) as u16)
        }
        _ => return None,
    })
}

/// Microseconds on CLOCK_MONOTONIC, the clock libei timestamps use.
fn monotonic_us() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let seconds = u64::try_from(now.tv_sec).unwrap_or(0);
    let nanoseconds = u64::try_from(now.tv_nsec).unwrap_or(0);
    seconds * 1_000_000 + nanoseconds / 1_000
}

#[cfg(test)]
mod button_tests {
    use mkc_core::input::PointerButton;

    use super::{button_from_evdev, button_to_evdev};

    #[test]
    fn buttons_round_trip_through_evdev() {
        let named = [
            (PointerButton::Left, 0x110),
            (PointerButton::Right, 0x111),
            (PointerButton::Middle, 0x112),
            (PointerButton::Back, 0x113),
            (PointerButton::Forward, 0x114),
            (PointerButton::Other(6), 0x115),
            (PointerButton::Other(16), 0x11f),
        ];
        for (button, code) in named {
            assert_eq!(button_to_evdev(button), Some(code), "{button:?}");
            assert_eq!(button_from_evdev(code), Some(button), "{code:#x}");
        }
        assert_eq!(button_to_evdev(PointerButton::Other(5)), None);
        assert_eq!(button_to_evdev(PointerButton::Other(17)), None);
        assert_eq!(button_from_evdev(0x120), None);
    }
}
