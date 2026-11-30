//! The physical-key spine: USB HID usages and their native equivalents.
//!
//! The tables in `generated.rs` come from Chromium's `dom_code_data.inc` (see
//! `third_party/chromium`), which maps each usage to a Linux evdev code, a Windows set-1 scan
//! code and a W3C UI Events `code` name. Windows virtual-key codes are deliberately absent: they
//! depend on the layout and are ambiguous (IntlBackslash and IntlRo both map to `VK_OEM_102`),
//! so they never identify a key on the wire.

mod generated;

use std::fmt;

use serde::{Deserialize, Serialize};

/// A key's physical identity: its USB HID usage, as `page << 16 | usage_id`.
///
/// `0x0007_0004` is the A key: usage 0x04 on the keyboard page, 0x07. Values missing from the
/// table are still valid and must be forwarded unchanged, so that a newer peer's keys, and above
/// all their releases, survive a trip through an older build.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HidUsage(pub u32);

/// XKB keycodes are evdev codes plus 8, because the X11 protocol reserves keycodes 0 to 7.
const XKB_OFFSET: u32 = 8;

impl HidUsage {
    /// Builds a usage from its HID page and usage ID.
    pub const fn new(page: u16, id: u16) -> Self {
        Self(((page as u32) << 16) | id as u32)
    }

    /// The usage page: 0x07 for keyboard keys, 0x0C for consumer keys such as volume and media
    /// keys, and 0x01 for system keys such as Sleep.
    pub const fn page(self) -> u16 {
        (self.0 >> 16) as u16
    }

    /// The usage ID within its page.
    pub const fn id(self) -> u16 {
        self.0 as u16
    }

    /// The key that produces a Linux evdev key code (a `KEY_*` value from
    /// `linux/input-event-codes.h`).
    pub const fn from_evdev(code: u16) -> Option<Self> {
        generated::evdev_to_usage(code)
    }

    /// This key's Linux evdev key code.
    pub const fn to_evdev(self) -> Option<u16> {
        generated::usage_to_evdev(self)
    }

    /// The key that produces an XKB keycode, as used in X11 and Wayland keymaps.
    pub const fn from_xkb(keycode: u32) -> Option<Self> {
        match keycode.checked_sub(XKB_OFFSET) {
            Some(evdev) if evdev <= u16::MAX as u32 => Self::from_evdev(evdev as u16),
            _ => None,
        }
    }

    /// This key's XKB keycode.
    pub const fn to_xkb(self) -> Option<u32> {
        match self.to_evdev() {
            Some(evdev) => Some(evdev as u32 + XKB_OFFSET),
            None => None,
        }
    }

    /// The key that produces a Windows set-1 make code.
    ///
    /// Extended keys carry the `0xE0` prefix in the high byte (`0xE01D` is the right Ctrl key),
    /// the form `KBDLLHOOKSTRUCT` reports through `LLKHF_EXTENDED` and `SendInput` takes through
    /// `KEYEVENTF_EXTENDEDKEY`.
    pub const fn from_win_scancode(scancode: u16) -> Option<Self> {
        generated::win_to_usage(scancode)
    }

    /// This key's Windows set-1 make code, with `0xE0` in the high byte for extended keys.
    ///
    /// Pause needs care: Windows sends it as the sequence `E1 1D 45`, which no single scan code
    /// expresses, and the table gives it `0x0045` (NumLock is `0xE045`), so an injector must send
    /// Pause by virtual-key code instead.
    pub const fn to_win_scancode(self) -> Option<u16> {
        generated::usage_to_win(self)
    }

    /// The W3C UI Events `code` name, such as `"KeyA"` or `"ControlRight"`.
    pub const fn code(self) -> Option<&'static str> {
        generated::usage_to_code(self)
    }

    /// The key with a W3C UI Events `code` name.
    pub fn from_code(code: &str) -> Option<Self> {
        generated::code_to_usage(code)
    }

    /// Every key in the table, in ascending usage order.
    pub fn all() -> impl Iterator<Item = Self> {
        generated::ALL.iter().copied()
    }
}

impl fmt::Debug for HidUsage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code() {
            Some(code) => write!(f, "HidUsage({code}, {:#010x})", self.0),
            None => write!(f, "HidUsage({:#010x})", self.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::HidUsage;

    /// Values checked against `linux/input-event-codes.h`, Microsoft's scan code tables and the
    /// HID Usage Tables, independently of the Chromium data.
    #[test]
    fn well_known_keys() {
        let cases = [
            (HidUsage::KEY_A, 0x0007_0004, 30, 0x001e, "KeyA"),
            (HidUsage::ESCAPE, 0x0007_0029, 1, 0x0001, "Escape"),
            (HidUsage::ENTER, 0x0007_0028, 28, 0x001c, "Enter"),
            (HidUsage::SPACE, 0x0007_002c, 57, 0x0039, "Space"),
            (HidUsage::F1, 0x0007_003a, 59, 0x003b, "F1"),
            (
                HidUsage::CONTROL_LEFT,
                0x0007_00e0,
                29,
                0x001d,
                "ControlLeft",
            ),
            (
                HidUsage::CONTROL_RIGHT,
                0x0007_00e4,
                97,
                0xe01d,
                "ControlRight",
            ),
            (HidUsage::ALT_RIGHT, 0x0007_00e6, 100, 0xe038, "AltRight"),
            (HidUsage::META_LEFT, 0x0007_00e3, 125, 0xe05b, "MetaLeft"),
            (
                HidUsage::INTL_BACKSLASH,
                0x0007_0064,
                86,
                0x0056,
                "IntlBackslash",
            ),
            (HidUsage::INTL_RO, 0x0007_0087, 89, 0x0073, "IntlRo"),
            (HidUsage::NUM_LOCK, 0x0007_0053, 69, 0xe045, "NumLock"),
            (HidUsage::PAUSE, 0x0007_0048, 119, 0x0045, "Pause"),
        ];
        for (key, usage, evdev, win, code) in cases {
            assert_eq!(key.0, usage, "{code} usage");
            assert_eq!(key.to_evdev(), Some(evdev), "{code} evdev");
            assert_eq!(key.to_xkb(), Some(u32::from(evdev) + 8), "{code} xkb");
            assert_eq!(key.to_win_scancode(), Some(win), "{code} Windows scan code");
            assert_eq!(key.code(), Some(code));
        }
    }

    #[test]
    fn every_mapping_round_trips() {
        let mut count = 0;
        for key in HidUsage::all() {
            count += 1;
            if let Some(evdev) = key.to_evdev() {
                assert_eq!(HidUsage::from_evdev(evdev), Some(key));
                assert_eq!(HidUsage::from_xkb(u32::from(evdev) + 8), Some(key));
            }
            if let Some(win) = key.to_win_scancode() {
                assert_eq!(HidUsage::from_win_scancode(win), Some(key));
            }
            if let Some(code) = key.code() {
                assert_eq!(HidUsage::from_code(code), Some(key));
            }
            assert_eq!(HidUsage::new(key.page(), key.id()), key);
        }
        assert!(count > 200, "only {count} keys in the table");
    }

    #[test]
    fn all_is_sorted_and_unique() {
        let keys: Vec<_> = HidUsage::all().collect();
        assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn unknown_values_map_to_nothing() {
        assert_eq!(HidUsage::from_xkb(3), None);
        assert_eq!(HidUsage::from_xkb(u32::MAX), None);
        assert_eq!(HidUsage::from_evdev(0), None);
        assert_eq!(HidUsage::from_win_scancode(0), None);
        assert_eq!(HidUsage::from_code("NoSuchKey"), None);
        let unknown = HidUsage(0x00ff_ffff);
        assert_eq!((unknown.to_evdev(), unknown.code()), (None, None));
        assert_eq!(format!("{unknown:?}"), "HidUsage(0x00ffffff)");
        assert_eq!(
            format!("{:?}", HidUsage::KEY_A),
            "HidUsage(KeyA, 0x00070004)"
        );
    }
}
