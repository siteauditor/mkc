//! The keyboard's lock keys and the mouse's buttons, as Windows sees them now.

use mkc_proto::message::Locks;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, VIRTUAL_KEY, VK_CAPITAL, VK_LBUTTON, VK_MBUTTON, VK_NUMLOCK,
    VK_RBUTTON, VK_SCROLL, VK_XBUTTON1, VK_XBUTTON2,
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
