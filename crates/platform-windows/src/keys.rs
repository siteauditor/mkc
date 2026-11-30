//! Windows key codes and mkc's HID-usage keys.
//!
//! Keys travel by scan code, Windows' code for a physical key; virtual-key codes depend on the
//! layout and are used only where a scan code cannot say enough.

use mkc_proto::HidUsage;

const VK_PAUSE: u32 = 0x13;
const VK_NUMLOCK: u32 = 0x90;

/// Low-level hooks report the left Ctrl that Windows fakes ahead of AltGr (right Alt, on layouts
/// that have AltGr) with this scan code. The receiving machine makes its own AltGr from right Alt,
/// so the fake must not travel.
pub const FAKE_ALTGR_CTRL_SCANCODE: u32 = 0x21D;

/// What a low-level keyboard hook event is, in mkc's terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKey {
    Key(HidUsage),
    FakeAltGrCtrl,
    Unmapped,
}

/// Classifies a hook event by its virtual-key code, scan code and extended flag.
///
/// `scan_from_vk` supplies the scan code, with `0xE0` in the high byte for extended keys, when the
/// event carries none, as some devices send.
pub fn classify(
    vk: u32,
    scan: u32,
    extended: bool,
    scan_from_vk: impl FnOnce(u32) -> u32,
) -> HookKey {
    if scan == FAKE_ALTGR_CTRL_SCANCODE {
        return HookKey::FakeAltGrCtrl;
    }
    // Pause and NumLock share make code 0x45; the virtual-key code tells them apart.
    match vk {
        VK_PAUSE => return HookKey::Key(HidUsage::PAUSE),
        VK_NUMLOCK => return HookKey::Key(HidUsage::NUM_LOCK),
        _ => {}
    }
    let code = if scan == 0 {
        scan_from_vk(vk)
    } else if extended {
        0xE000 | (scan & 0xFF)
    } else {
        scan & 0xFF
    };
    u16::try_from(code)
        .ok()
        .and_then(HidUsage::from_win_scancode)
        .map_or(HookKey::Unmapped, HookKey::Key)
}

/// How `SendInput` produces a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Injection {
    /// By scan code, with `KEYEVENTF_EXTENDEDKEY` for keys whose code has the `0xE0` prefix.
    Scan { scan: u16, extended: bool },
    /// By virtual-key code, for keys no scan code expresses.
    VirtualKey { vk: u16, scan: u16 },
}

/// How to inject `key`, or `None` if Windows has no code for it.
pub fn injection(key: HidUsage) -> Option<Injection> {
    // Pause sends the sequence E1 1D 45, which KEYEVENTF_EXTENDEDKEY cannot express.
    if key == HidUsage::PAUSE {
        return Some(Injection::VirtualKey {
            vk: VK_PAUSE as u16,
            scan: 0x45,
        });
    }
    let code = key.to_win_scancode()?;
    Some(Injection::Scan {
        scan: code & 0xFF,
        extended: code >> 8 == 0xE0,
    })
}

/// Whether holding `key` repeats it. Modifiers and lock keys do not, as on Windows' own keyboards.
pub fn repeats(key: HidUsage) -> bool {
    !matches!(
        key,
        HidUsage::CONTROL_LEFT
            | HidUsage::CONTROL_RIGHT
            | HidUsage::SHIFT_LEFT
            | HidUsage::SHIFT_RIGHT
            | HidUsage::ALT_LEFT
            | HidUsage::ALT_RIGHT
            | HidUsage::META_LEFT
            | HidUsage::META_RIGHT
            | HidUsage::CAPS_LOCK
            | HidUsage::NUM_LOCK
            | HidUsage::SCROLL_LOCK
    )
}

#[cfg(test)]
mod tests {
    use mkc_proto::HidUsage;

    use super::{HookKey, Injection, classify, injection, repeats};

    fn no_lookup(_vk: u32) -> u32 {
        panic!("classify looked up a scan code it already had")
    }

    #[test]
    fn hook_events_map_by_scan_code() {
        assert_eq!(
            classify(0x41, 0x1E, false, no_lookup),
            HookKey::Key(HidUsage::KEY_A)
        );
        // Right Ctrl is left Ctrl's scan code with the extended flag.
        assert_eq!(
            classify(0xA3, 0x1D, true, no_lookup),
            HookKey::Key(HidUsage::CONTROL_RIGHT)
        );
        assert_eq!(
            classify(0xA2, 0x1D, false, no_lookup),
            HookKey::Key(HidUsage::CONTROL_LEFT)
        );
    }

    #[test]
    fn pause_numlock_and_the_altgr_ctrl_are_special() {
        assert_eq!(
            classify(0x13, 0x45, false, no_lookup),
            HookKey::Key(HidUsage::PAUSE)
        );
        assert_eq!(
            classify(0x90, 0x45, true, no_lookup),
            HookKey::Key(HidUsage::NUM_LOCK)
        );
        assert_eq!(
            classify(0xA2, 0x21D, false, no_lookup),
            HookKey::FakeAltGrCtrl
        );
    }

    #[test]
    fn events_without_a_scan_code_use_the_virtual_key() {
        let lookup = |vk| {
            assert_eq!(vk, 0xAD);
            0xE020
        };
        assert_eq!(
            classify(0xAD, 0, false, lookup),
            HookKey::Key(HidUsage::AUDIO_VOLUME_MUTE)
        );
        assert_eq!(classify(0xFF, 0, false, |_| 0), HookKey::Unmapped);
    }

    #[test]
    fn injection_uses_scan_codes_except_for_pause() {
        assert_eq!(
            injection(HidUsage::KEY_A),
            Some(Injection::Scan {
                scan: 0x1E,
                extended: false
            })
        );
        assert_eq!(
            injection(HidUsage::ALT_RIGHT),
            Some(Injection::Scan {
                scan: 0x38,
                extended: true
            })
        );
        assert_eq!(
            injection(HidUsage::PAUSE),
            Some(Injection::VirtualKey {
                vk: 0x13,
                scan: 0x45
            })
        );
        // Every key Windows can produce goes back in the way it came out.
        for key in HidUsage::all() {
            let Some(Injection::Scan { scan, extended }) = injection(key) else {
                continue;
            };
            let vk = if key == HidUsage::NUM_LOCK { 0x90 } else { 0 };
            assert_eq!(
                classify(vk, u32::from(scan), extended, |_| 0),
                HookKey::Key(key),
                "{key:?}"
            );
        }
    }

    #[test]
    fn modifiers_and_locks_do_not_repeat() {
        assert!(repeats(HidUsage::KEY_A));
        assert!(repeats(HidUsage::ARROW_DOWN));
        assert!(!repeats(HidUsage::SHIFT_LEFT));
        assert!(!repeats(HidUsage::CAPS_LOCK));
    }
}
