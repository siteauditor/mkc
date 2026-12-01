//! The keyboard's lock keys and the mouse's buttons, as Windows sees them now.

use mkc_proto::HidUsage;
use mkc_proto::message::Locks;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, VIRTUAL_KEY, VK_CAPITAL, VK_LBUTTON, VK_LCONTROL, VK_LMENU,
    VK_LSHIFT, VK_LWIN, VK_MBUTTON, VK_NUMLOCK, VK_RBUTTON, VK_RCONTROL, VK_RMENU, VK_RSHIFT,
    VK_RWIN, VK_SCROLL, VK_XBUTTON1, VK_XBUTTON2,
};

/// Whether Caps Lock, Num Lock and Scroll Lock are on.
pub fn locks() -> Locks {
    let on = |key: VIRTUAL_KEY| {
        // SAFETY: the call takes no pointers.
        let state = unsafe { GetKeyState(i32::from(key.0)) };
        state & 1 != 0
    };
    Locks {
        caps: on(VK_CAPITAL),
        num: on(VK_NUMLOCK),
        scroll: on(VK_SCROLL),
    }
}

/// The modifier keys held down now, such as a Shift held while the pointer crosses.
pub fn modifiers_held() -> Vec<HidUsage> {
    [
        (VK_LSHIFT, HidUsage::SHIFT_LEFT),
        (VK_RSHIFT, HidUsage::SHIFT_RIGHT),
        (VK_LCONTROL, HidUsage::CONTROL_LEFT),
        (VK_RCONTROL, HidUsage::CONTROL_RIGHT),
        (VK_LMENU, HidUsage::ALT_LEFT),
        (VK_RMENU, HidUsage::ALT_RIGHT),
        (VK_LWIN, HidUsage::META_LEFT),
        (VK_RWIN, HidUsage::META_RIGHT),
    ]
    .into_iter()
    .filter(|(key, _)| {
        // SAFETY: the call takes no pointers.
        let state = unsafe { GetAsyncKeyState(i32::from(key.0)) };
        state < 0
    })
    .map(|(_, usage)| usage)
    .collect()
}

/// Whether any mouse button is down, as during a drag.
pub fn any_button_held() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .into_iter()
        .any(|key| {
            // SAFETY: the call takes no pointers.
            let state = unsafe { GetAsyncKeyState(i32::from(key.0)) };
            state < 0
        })
}
