//! The hooks, the injector and the clipboard against a real Windows desktop, as GitHub's Windows
//! runners provide. Input injected without mkc's mark stands in for the user's own.

#![cfg(windows)]

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use mkc_core::input::{InputEvent, PointerButton};
use mkc_platform_windows::clipboard::ClipboardListener;
use mkc_platform_windows::display;
use mkc_platform_windows::hook::{HookEvent, Hooks, Mode};
use mkc_platform_windows::inject::Injector;
use mkc_proto::HidUsage;
use windows::Win32::Foundation::{HANDLE, POINT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetCursorPos, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

/// The tests share one keyboard, mouse and clipboard, so they take turns.
fn desktop() -> MutexGuard<'static, ()> {
    static DESKTOP: Mutex<()> = Mutex::new(());
    display::use_physical_pixels();
    DESKTOP.lock().unwrap_or_else(PoisonError::into_inner)
}

fn foreign(input: INPUT) {
    // SAFETY: one valid INPUT structure, with its size.
    let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    assert_eq!(sent, 1, "SendInput refused the event");
}

fn foreign_key(scan: u16, pressed: bool) {
    let up = if pressed {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    foreign(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: KEYEVENTF_SCANCODE | up,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    });
}

fn foreign_mouse(dx: i32, data: u32, flags: MOUSE_EVENT_FLAGS) {
    foreign(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy: 0,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    });
}

/// Input events reported within `wait`, until `count` have arrived.
fn reported(hooks: &Hooks, count: usize, wait: Duration) -> Vec<InputEvent> {
    let deadline = Instant::now() + wait;
    let mut events = Vec::new();
    while events.len() < count
        && let Some(left) = deadline.checked_duration_since(Instant::now())
    {
        match hooks.events().recv_timeout(left) {
            Ok(HookEvent::Input(event)) => events.push(event),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    events
}

fn key(key: HidUsage, pressed: bool) -> InputEvent {
    InputEvent::Key { key, pressed }
}

fn cursor() -> (i32, i32) {
    let mut at = POINT::default();
    // SAFETY: `at` is a live POINT.
    unsafe { GetCursorPos(&mut at) }.expect("reading the cursor position");
    (at.x, at.y)
}

fn park() -> (i32, i32) {
    display::monitors()
        .first()
        .expect("the session has a monitor")
        .center()
}

#[test]
fn hooks_swallow_and_report_the_users_input_while_remote() {
    let _desktop = desktop();
    let hooks = Hooks::start(Mode::Remote { park: park() }).expect("starting the hooks");
    foreign_key(0x1E, true);
    foreign_key(0x1E, false);
    foreign_mouse(0, 120, MOUSEEVENTF_WHEEL);
    foreign_mouse(0, 0, MOUSEEVENTF_LEFTDOWN);
    foreign_mouse(0, 0, MOUSEEVENTF_LEFTUP);
    foreign_mouse(25, 0, MOUSEEVENTF_MOVE);
    let events = reported(&hooks, 6, Duration::from_secs(3));

    for expected in [
        key(HidUsage::KEY_A, true),
        key(HidUsage::KEY_A, false),
        InputEvent::ScrollDiscrete {
            x120: 0,
            y120: -120,
        },
        InputEvent::Button {
            button: PointerButton::Left,
            pressed: true,
        },
        InputEvent::Button {
            button: PointerButton::Left,
            pressed: false,
        },
    ] {
        assert!(
            events.contains(&expected),
            "{expected:?} missing from {events:?}"
        );
    }
    // Pointer speed and acceleration scale relative moves, so only the direction is certain.
    assert!(
        events
            .iter()
            .any(|event| matches!(event, InputEvent::PointerMotion { dx, .. } if *dx > 0.0)),
        "no rightward motion in {events:?}"
    );
}

#[test]
fn mkcs_own_input_passes_the_hooks_unreported() {
    let _desktop = desktop();
    let hooks = Hooks::start(Mode::Remote { park: park() }).expect("starting the hooks");
    let mut injector = Injector::new();
    injector.send(key(HidUsage::SHIFT_LEFT, true)).unwrap();
    injector.send(key(HidUsage::SHIFT_LEFT, false)).unwrap();
    injector
        .send(InputEvent::ScrollDiscrete { x120: 0, y120: 120 })
        .unwrap();
    // A key of the user's afterwards shows the hooks have handled everything before it.
    foreign_key(0x1F, true);
    foreign_key(0x1F, false);
    let events = reported(&hooks, 2, Duration::from_secs(3));
    assert_eq!(
        events,
        [key(HidUsage::KEY_S, true), key(HidUsage::KEY_S, false)]
    );
}

#[test]
fn the_injector_places_the_cursor_exactly() {
    let _desktop = desktop();
    let monitor = *display::monitors()
        .first()
        .expect("the session has a monitor");
    let start = (monitor.left + 100, monitor.top + 100);
    display::warp_cursor(start).expect("placing the cursor");
    let mut injector = Injector::new();
    injector
        .send(InputEvent::PointerMotion { dx: 37.0, dy: 21.0 })
        .unwrap();
    // Fractions carry over: two half pixels make one.
    for _ in 0..2 {
        injector
            .send(InputEvent::PointerMotion { dx: 0.5, dy: 0.0 })
            .unwrap();
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(cursor(), (start.0 + 38, start.1 + 21));
}

#[test]
fn the_clipboard_tells_its_own_writes_from_other_apps() {
    let _desktop = desktop();
    let clipboard = ClipboardListener::start().expect("starting the clipboard listener");
    clipboard.write_text("written by mkc").unwrap();
    let change = clipboard
        .changes()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert!(change.own, "{change:?}");
    assert_eq!(change.text, None);

    another_app_writes("written by another app");
    let change = loop {
        let change = clipboard
            .changes()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        if !change.own {
            break change;
        }
    };
    assert_eq!(
        change.text.as_deref(),
        Some("written by another app"),
        "{change:?}"
    );
    assert!(!change.sensitive);
    assert_eq!(
        clipboard.read_text().unwrap().as_deref(),
        Some("written by another app")
    );
}

/// Writes text the way any other application does: through a window of its own, without mkc's
/// marker format.
fn another_app_writes(text: &str) {
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: a message-only window of the system's STATIC class, owned by this thread, opens the
    // clipboard; the memory block is sized for `units` and handed to the clipboard on success.
    unsafe {
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("another app"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
        .expect("creating the other app's window");
        OpenClipboard(Some(window)).expect("opening the clipboard");
        EmptyClipboard().expect("emptying the clipboard");
        let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2).expect("allocating");
        let pointer = GlobalLock(memory).cast::<u16>();
        assert!(!pointer.is_null());
        std::ptr::copy_nonoverlapping(units.as_ptr(), pointer, units.len());
        let _ = GlobalUnlock(memory);
        SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(memory.0)))
            .expect("setting the clipboard text");
        CloseClipboard().expect("closing the clipboard");
        let _ = DestroyWindow(window);
    }
}
