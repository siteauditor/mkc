//! Injects input with `SendInput`. Every event carries mkc's mark, so mkc's own hooks let it
//! through.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use mkc_core::input::{InputEvent, PointerButton};
use mkc_proto::HidUsage;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, SPI_GETKEYBOARDDELAY, SPI_GETKEYBOARDSPEED, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SystemParametersInfoW, XBUTTON1, XBUTTON2,
};

use crate::display::{ScreenRect, virtual_screen};
use crate::keys::{self, Injection};

/// The `dwExtraInfo` mark on every event mkc injects: "mkc" in ASCII.
pub const MKC_MARK: usize = 0x006D_6B63;

/// Touchpad scrolling, in pixels, that makes one wheel notch (120 units). Windows has no pixel
/// scrolling, so this is a first estimate to tune against real touchpads.
const SMOOTH_PIXELS_PER_NOTCH: f64 = 48.0;

/// Injects mkc's input events and remembers what it holds down, to release it all on drop.
pub struct Injector {
    /// Sub-pixel motion not yet applied.
    motion: (f64, f64),
    /// Touchpad scrolling not yet worth a wheel unit.
    scroll: (f64, f64),
    keys_down: Vec<HidUsage>,
    buttons_down: Vec<PointerButton>,
    repeater: Repeater,
}

impl Injector {
    pub fn new() -> Self {
        let (delay, interval) = keyboard_repeat_timing();
        Self {
            motion: (0.0, 0.0),
            scroll: (0.0, 0.0),
            keys_down: Vec::new(),
            buttons_down: Vec::new(),
            repeater: Repeater::start(delay, interval),
        }
    }

    pub fn send(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::PointerMotion { dx, dy } => self.move_by(dx, dy),
            InputEvent::Button { button, pressed } => self.button(button, pressed),
            InputEvent::ScrollDiscrete { x120, y120 } => wheel(x120, y120),
            InputEvent::ScrollSmooth { dx, dy } => self.smooth_scroll(dx, dy),
            InputEvent::ScrollStop { .. } => Ok(()),
            InputEvent::Key { key, pressed } => self.key(key, pressed),
        }
    }

    /// Releases every key and button this injector holds down, newest first.
    pub fn release_all(&mut self) -> Result<()> {
        self.repeater.stop_key();
        let mut result = Ok(());
        for key in std::mem::take(&mut self.keys_down).into_iter().rev() {
            if let Some(injection) = keys::injection(key)
                && let Err(err) = send_inputs(&[key_input(injection, false)])
            {
                result = Err(err);
            }
        }
        for button in std::mem::take(&mut self.buttons_down).into_iter().rev() {
            if let Err(err) = send_button(button, false) {
                result = Err(err);
            }
        }
        result
    }

    /// Moves the cursor by a delta in physical pixels, carrying fractions to the next move.
    /// Absolute coordinates place the cursor exactly; relative ones would pass through the user's
    /// pointer speed and acceleration.
    fn move_by(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.motion.0 += dx;
        self.motion.1 += dy;
        let step = (self.motion.0.trunc(), self.motion.1.trunc());
        if step == (0.0, 0.0) {
            return Ok(());
        }
        self.motion.0 -= step.0;
        self.motion.1 -= step.1;
        let mut at = POINT::default();
        // SAFETY: `at` is a live POINT.
        unsafe { GetCursorPos(&mut at) }.context("reading the cursor position")?;
        let target = (
            at.x.saturating_add(step.0 as i32),
            at.y.saturating_add(step.1 as i32),
        );
        let (x, y) = normalize(virtual_screen(), target);
        send_inputs(&[mouse_input(
            x,
            y,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )])
    }

    fn button(&mut self, button: PointerButton, pressed: bool) -> Result<()> {
        send_button(button, pressed)?;
        self.buttons_down.retain(|held| *held != button);
        if pressed {
            self.buttons_down.push(button);
        }
        Ok(())
    }

    fn smooth_scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.scroll.0 += dx * 120.0 / SMOOTH_PIXELS_PER_NOTCH;
        self.scroll.1 += dy * 120.0 / SMOOTH_PIXELS_PER_NOTCH;
        let units = (self.scroll.0.trunc(), self.scroll.1.trunc());
        self.scroll.0 -= units.0;
        self.scroll.1 -= units.1;
        wheel(units.0 as i32, units.1 as i32)
    }

    fn key(&mut self, key: HidUsage, pressed: bool) -> Result<()> {
        let injection =
            keys::injection(key).with_context(|| format!("{key:?} has no Windows scan code"))?;
        send_inputs(&[key_input(injection, pressed)])?;
        self.keys_down.retain(|held| *held != key);
        if pressed {
            self.keys_down.push(key);
        }
        if keys::repeats(key) {
            if pressed {
                self.repeater.press(injection);
            } else {
                self.repeater.release(injection);
            }
        }
        Ok(())
    }
}

impl Default for Injector {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

/// `SendInput`'s absolute coordinates for a pixel. The virtual desktop spans 0 to 65535 on each
/// axis, and Windows truncates when it converts back to pixels, so this rounds up.
pub fn normalize(screen: ScreenRect, (x, y): (i32, i32)) -> (i32, i32) {
    fn axis(value: i32, start: i32, length: i32) -> i32 {
        let length = i64::from(length.max(1));
        let offset = (i64::from(value) - i64::from(start)).clamp(0, length - 1);
        ((offset * 65536 + length - 1) / length).min(65535) as i32
    }
    (
        axis(x, screen.left, screen.width()),
        axis(y, screen.top, screen.height()),
    )
}

fn wheel(x120: i32, y120: i32) -> Result<()> {
    let mut inputs = Vec::new();
    // Windows counts a positive wheel delta as scrolling up, the opposite of mkc's model.
    if y120 != 0 {
        inputs.push(mouse_input(
            0,
            0,
            y120.wrapping_neg() as u32,
            MOUSEEVENTF_WHEEL,
        ));
    }
    if x120 != 0 {
        inputs.push(mouse_input(0, 0, x120 as u32, MOUSEEVENTF_HWHEEL));
    }
    send_inputs(&inputs)
}

fn send_button(button: PointerButton, pressed: bool) -> Result<()> {
    let x = |flag| (flag, 0);
    let (flags, data) = match (button, pressed) {
        (PointerButton::Left, true) => x(MOUSEEVENTF_LEFTDOWN),
        (PointerButton::Left, false) => x(MOUSEEVENTF_LEFTUP),
        (PointerButton::Right, true) => x(MOUSEEVENTF_RIGHTDOWN),
        (PointerButton::Right, false) => x(MOUSEEVENTF_RIGHTUP),
        (PointerButton::Middle, true) => x(MOUSEEVENTF_MIDDLEDOWN),
        (PointerButton::Middle, false) => x(MOUSEEVENTF_MIDDLEUP),
        (PointerButton::Back, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON1)),
        (PointerButton::Back, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
        (PointerButton::Forward, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON2)),
        (PointerButton::Forward, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
        // SendInput knows five buttons only.
        (PointerButton::Other(_), _) => return Ok(()),
    };
    send_inputs(&[mouse_input(0, 0, data, flags)])
}

fn key_input(injection: Injection, pressed: bool) -> INPUT {
    let up = if pressed {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    let ki = match injection {
        Injection::Scan { scan, extended } => KEYBDINPUT {
            wVk: VIRTUAL_KEY(0),
            wScan: scan,
            dwFlags: KEYEVENTF_SCANCODE
                | up
                | if extended {
                    KEYEVENTF_EXTENDEDKEY
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
            time: 0,
            dwExtraInfo: MKC_MARK,
        },
        Injection::VirtualKey { vk, scan } => KEYBDINPUT {
            wVk: VIRTUAL_KEY(vk),
            wScan: scan,
            dwFlags: up,
            time: 0,
            dwExtraInfo: MKC_MARK,
        },
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    }
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: MKC_MARK,
            },
        },
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: the slice holds valid INPUT structures and the size passed is theirs.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        // User Interface Privilege Isolation blocks input to windows of higher integrity, and
        // SendInput then reports nothing more than a count.
        bail!(
            "SendInput delivered {sent} of {} events ({}); the focused window may run elevated",
            inputs.len(),
            windows::core::Error::from_thread()
        );
    }
    Ok(())
}

/// Windows' typematic delay and repeat interval. Its settings are 0 to 3 for a delay of roughly
/// 250 ms to 1 s, and 0 to 31 for roughly 2.5 to 30 repeats a second.
fn keyboard_repeat_timing() -> (Duration, Duration) {
    let (mut delay, mut speed) = (1u32, 31u32);
    // SAFETY: each call writes one u32 through a pointer to a live local.
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETKEYBOARDDELAY,
            0,
            Some((&raw mut delay).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let _ = SystemParametersInfoW(
            SPI_GETKEYBOARDSPEED,
            0,
            Some((&raw mut speed).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    let delay = Duration::from_millis(250 * (u64::from(delay.min(3)) + 1));
    let rate = 2.5 + f64::from(speed.min(31)) * (30.0 - 2.5) / 31.0;
    (delay, Duration::from_secs_f64(1.0 / rate))
}

/// Repeats the key held down most recently, because injected key presses never autorepeat.
struct Repeater {
    shared: Arc<RepeatShared>,
    thread: Option<JoinHandle<()>>,
}

struct RepeatShared {
    state: Mutex<RepeatState>,
    wake: Condvar,
}

struct RepeatState {
    /// The key repeating and when it next repeats.
    held: Option<(Injection, Instant)>,
    delay: Duration,
    interval: Duration,
    stop: bool,
}

impl Repeater {
    fn start(delay: Duration, interval: Duration) -> Self {
        let shared = Arc::new(RepeatShared {
            state: Mutex::new(RepeatState {
                held: None,
                delay,
                interval,
                stop: false,
            }),
            wake: Condvar::new(),
        });
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("mkc-key-repeat".into())
            .spawn(move || {
                let _ = crate::priority::prioritize_thread(crate::priority::Urgency::Input);
                repeat(&thread_shared);
            })
            .ok();
        Self { shared, thread }
    }

    fn lock(&self) -> MutexGuard<'_, RepeatState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn press(&self, key: Injection) {
        let mut state = self.lock();
        state.held = Some((key, Instant::now() + state.delay));
        self.shared.wake.notify_one();
    }

    fn release(&self, key: Injection) {
        let mut state = self.lock();
        if state.held.is_some_and(|(held, _)| held == key) {
            state.held = None;
        }
        self.shared.wake.notify_one();
    }

    fn stop_key(&self) {
        self.lock().held = None;
        self.shared.wake.notify_one();
    }
}

impl Drop for Repeater {
    fn drop(&mut self) {
        self.lock().stop = true;
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn repeat(shared: &RepeatShared) {
    let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if state.stop {
            return;
        }
        let Some((key, due)) = state.held else {
            state = shared
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let now = Instant::now();
        if now < due {
            state = shared
                .wake
                .wait_timeout(state, due - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            continue;
        }
        state.held = Some((key, due + state.interval));
        drop(state);
        // A repeat is another press without a release, as a keyboard's own repeat is.
        let _ = send_inputs(&[key_input(key, true)]);
        state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
    }
}

#[cfg(test)]
mod tests {
    use super::{ScreenRect, normalize};

    fn truncating_pixel(normalized: i32, start: i32, length: i32) -> i32 {
        start + (i64::from(normalized) * i64::from(length) / 65536) as i32
    }

    #[test]
    fn normalized_coordinates_land_on_the_intended_pixel() {
        let screens = [
            ScreenRect {
                left: 0,
                top: 0,
                right: 1024,
                bottom: 768,
            },
            ScreenRect {
                left: 0,
                top: 0,
                right: 3926,
                bottom: 1080,
            },
            ScreenRect {
                left: -1920,
                top: -312,
                right: 2560,
                bottom: 1080,
            },
        ];
        for screen in screens {
            for x in [
                screen.left,
                screen.left + 1,
                screen.center().0,
                screen.right - 1,
            ] {
                let (nx, ny) = normalize(screen, (x, screen.top));
                assert!((0..=65535).contains(&nx));
                assert_eq!(
                    truncating_pixel(nx, screen.left, screen.width()),
                    x,
                    "{screen:?}"
                );
                assert_eq!(
                    truncating_pixel(ny, screen.top, screen.height()),
                    screen.top
                );
            }
        }
    }

    #[test]
    fn coordinates_outside_the_screen_clamp_to_its_edge() {
        let screen = ScreenRect {
            left: 0,
            top: 0,
            right: 1024,
            bottom: 768,
        };
        assert_eq!(normalize(screen, (-50, 5000)).0, 0);
        assert_eq!(
            truncating_pixel(normalize(screen, (-50, 5000)).1, 0, 768),
            767
        );
    }
}
