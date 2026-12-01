//! X11 sessions, as Xfce, MATE, Cinnamon and older desktops run them. mkc talks to the X server
//! over x11rb's own connection, so no X library is linked or loaded.
//!
//! - **Injection** goes through XTest. The pointer is placed by absolute position, so the
//!   controlling machine's already-accelerated motion is not accelerated again.
//! - **Edges** are watched through XInput 2 raw motion, which arrives whichever window the
//!   pointer is over. Motion that pushes outward while the pointer sits on an outer edge is a
//!   crossing; that works on every X server, with or without pointer barriers.
//! - **Capture** grabs the pointer and the keyboard with an invisible cursor, parks the pointer,
//!   and reads motion as the distance from the parking point, as Synergy has long done.
//! - **This machine's own input** shows as raw events from devices other than XTest's.
//!
//! Under XWayland, X11 is a guest of a Wayland desktop, whose portals mkc uses instead: [`X11`]
//! refuses to connect there.

use std::cell::Cell;
use std::os::fd::{AsRawFd, RawFd};

use anyhow::{Context, Result, bail, ensure};
use mkc_core::input::PointerButton;
use mkc_core::layout::Rect;
use mkc_proto::HidUsage;
use mkc_proto::message::Locks;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _, EventMask, GrabMode, GrabStatus, Window};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

mod clipboard;

pub use clipboard::{Clipboard, ClipboardEvent};

/// XTest's event types.
const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION_NOTIFY: u8 = 6;
/// Shift, Control, Mod1 (Alt) and Mod4 (Super): the modifiers a hotkey may hold. Caps Lock and
/// Num Lock are left out, so hotkeys work whatever their state.
pub const HOTKEY_MODIFIERS: u16 = 0x01 | 0x04 | 0x08 | 0x40;
/// Caps Lock's and Num Lock's modifiers, which a grab must allow either way.
const LOCK_MODIFIERS: [u16; 4] = [0, 0x02, 0x10, 0x02 | 0x10];

/// XInput 2's pseudo-device for every master device.
const ALL_MASTER_DEVICES: u16 = 1;

/// A connection to the X server of this session.
pub struct X11 {
    conn: RustConnection,
    root: Window,
    /// The screen's size, which changes with the monitors.
    width: Cell<u16>,
    height: Cell<u16>,
    /// A cursor with no visible pixel, shown while the pointer is on another machine.
    invisible: xproto::Cursor,
    /// XTest's own devices, whose input is mkc's.
    xtest_devices: Vec<u16>,
}

/// What the X server reports that mkc acts on.
#[derive(Debug, Clone)]
pub enum Input {
    /// Pointer motion from device `source`, already accelerated, as raw events carry it.
    RawMotion { source: u16, dx: f64, dy: f64 },
    /// A key or button from device `source` went down.
    RawPress { source: u16 },
    /// While grabbed: the pointer is at (`x`, `y`).
    Motion { x: i32, y: i32 },
    /// While grabbed: a key changed state. Otherwise, a hotkey grabbed by
    /// [`X11::grab_hotkeys`] was pressed. `modifiers` holds Shift, Control, Alt and Super, as
    /// X's modifier mask.
    Key {
        key: HidUsage,
        pressed: bool,
        modifiers: u16,
    },
    /// While grabbed: a button changed state. Buttons 4 to 7 are wheel notches.
    Button { button: u8, pressed: bool },
    /// Something for [`Clipboard::handle`].
    Clipboard(Box<Event>),
    /// Monitors came, went, moved or changed resolution: [`X11::monitors`] tells how they are
    /// now.
    ScreensChanged,
}

impl X11 {
    /// Connects to the X server `$DISPLAY` names, if this session is X11 and the server offers
    /// what mkc needs.
    pub fn connect() -> Result<Self> {
        Self::connect_to(None)
    }

    /// Connects to the X server `display`, such as `:1`, or else to `$DISPLAY`'s.
    pub fn connect_to(display: Option<&str>) -> Result<Self> {
        let (conn, screen) =
            RustConnection::connect(display).context("connecting to the X server")?;
        let has = |name: &'static str| -> Result<bool> {
            Ok(conn
                .extension_information(name)
                .with_context(|| format!("asking the X server for {name}"))?
                .is_some())
        };
        if has("XWAYLAND")? {
            bail!("this X server is XWayland: mkc uses the Wayland desktop's own way instead");
        }
        for (name, what) in [
            ("XTEST", "to inject input"),
            ("XInputExtension", "to watch input"),
            ("XKEYBOARD", "to tell key repeats from presses"),
        ] {
            ensure!(
                has(name)?,
                "the X server lacks {name}, which mkc needs {what}"
            );
        }
        let version = conn
            .xinput_xi_query_version(2, 2)?
            .reply()
            .context("asking for XInput 2")?;
        ensure!(
            (version.major_version, version.minor_version) >= (2, 2),
            "the X server offers XInput {}.{}, and mkc needs 2.2",
            version.major_version,
            version.minor_version
        );
        // Without this, a held key reaches mkc as release and press pairs, which the other
        // machine would type as separate keystrokes.
        conn.xkb_use_extension(1, 0)?.reply()?;
        conn.xkb_per_client_flags(
            xkb::ID::USE_CORE_KBD.into(),
            xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT,
            xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT,
            xkb::BoolCtrl::from(0u32),
            xkb::BoolCtrl::from(0u32),
            xkb::BoolCtrl::from(0u32),
        )?
        .reply()?;

        let screen = &conn.setup().roots[screen];
        let (root, width, height) = (screen.root, screen.width_in_pixels, screen.height_in_pixels);
        let invisible = invisible_cursor(&conn, root)?;
        let xtest_devices = xtest_devices(&conn)?;
        // Monitors plugged in, unplugged or rearranged move the edges.
        if has("RANDR")? {
            conn.randr_query_version(1, 5)?.reply()?;
            conn.randr_select_input(
                root,
                randr::NotifyMask::SCREEN_CHANGE
                    | randr::NotifyMask::CRTC_CHANGE
                    | randr::NotifyMask::OUTPUT_CHANGE,
            )?;
        }
        Ok(Self {
            conn,
            root,
            width: Cell::new(width),
            height: Cell::new(height),
            invisible,
            xtest_devices,
        })
    }

    /// The connection's socket, to wait on for events.
    pub fn fd(&self) -> RawFd {
        self.conn.stream().as_raw_fd()
    }

    /// The monitors, as RandR reports them; the whole screen if it reports none.
    pub fn monitors(&self) -> Result<Vec<Rect>> {
        let monitors = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| {
                reply
                    .monitors
                    .iter()
                    .map(|monitor| {
                        Rect::new(
                            i32::from(monitor.x),
                            i32::from(monitor.y),
                            i32::from(monitor.width),
                            i32::from(monitor.height),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if monitors.is_empty() {
            return Ok(vec![Rect::new(
                0,
                0,
                i32::from(self.width.get()),
                i32::from(self.height.get()),
            )]);
        }
        Ok(monitors)
    }

    /// Where the pointer is.
    pub fn pointer(&self) -> Result<(i32, i32)> {
        Ok(self.pointer_and_buttons()?.0)
    }

    /// Where the pointer is, and whether a button is held, as while dragging or in a menu
    /// that holds the pointer.
    pub fn pointer_and_buttons(&self) -> Result<((i32, i32), bool)> {
        let reply = self.conn.query_pointer(self.root)?.reply()?;
        let held = u16::from(reply.mask)
            & u16::from(
                xproto::KeyButMask::BUTTON1
                    | xproto::KeyButMask::BUTTON2
                    | xproto::KeyButMask::BUTTON3,
            )
            != 0;
        Ok(((i32::from(reply.root_x), i32::from(reply.root_y)), held))
    }

    /// Moves the pointer to (`x`, `y`), as input would.
    pub fn place(&self, (x, y): (i32, i32)) -> Result<()> {
        let clamp = |value: i32| {
            i16::try_from(value).unwrap_or(if value < 0 { i16::MIN } else { i16::MAX })
        };
        self.conn
            .xtest_fake_input(MOTION_NOTIFY, 0, 0, self.root, clamp(x), clamp(y), 0)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Moves the pointer by (`dx`, `dy`), as a mouse would, acceleration and all.
    pub fn nudge(&self, dx: i16, dy: i16) -> Result<()> {
        self.conn
            .xtest_fake_input(MOTION_NOTIFY, 1, 0, self.root, dx, dy, 0)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Presses or releases `key`.
    pub fn key(&self, key: HidUsage, pressed: bool) -> Result<()> {
        let code = key
            .to_xkb()
            .and_then(|code| u8::try_from(code).ok())
            .with_context(|| format!("{key:?} has no X keycode"))?;
        let kind = if pressed { KEY_PRESS } else { KEY_RELEASE };
        self.conn
            .xtest_fake_input(kind, code, 0, self.root, 0, 0, 0)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Presses or releases `button`.
    pub fn button(&self, button: PointerButton, pressed: bool) -> Result<()> {
        self.press_button(x_button(button)?, pressed)
    }

    /// Turns the wheel `notches` times: down or right when positive.
    pub fn wheel(&self, horizontal: bool, notches: i32) -> Result<()> {
        let button = match (horizontal, notches > 0) {
            (false, false) => 4,
            (false, true) => 5,
            (true, false) => 6,
            (true, true) => 7,
        };
        for _ in 0..notches.unsigned_abs() {
            self.press_button(button, true)?;
            self.press_button(button, false)?;
        }
        Ok(())
    }

    fn press_button(&self, button: u8, pressed: bool) -> Result<()> {
        let kind = if pressed {
            BUTTON_PRESS
        } else {
            BUTTON_RELEASE
        };
        self.conn
            .xtest_fake_input(kind, button, 0, self.root, 0, 0, 0)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Reports raw input from every device: motion, and with `presses`, keys and buttons too.
    pub fn watch_raw(&self, presses: bool) -> Result<()> {
        let mut mask = XIEventMask::RAW_MOTION;
        if presses {
            mask = mask | XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_BUTTON_PRESS;
        }
        self.conn.xinput_xi_select_events(
            self.root,
            &[xinput::EventMask {
                deviceid: ALL_MASTER_DEVICES,
                mask: vec![mask],
            }],
        )?;
        self.conn.flush()?;
        Ok(())
    }

    /// Takes the pointer and the keyboard from every other client, with the pointer hidden.
    pub fn grab(&self) -> Result<()> {
        let mask = EventMask::POINTER_MOTION | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE;
        let pointer = self
            .conn
            .grab_pointer(
                false,
                self.root,
                mask,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                self.invisible,
                x11rb::CURRENT_TIME,
            )?
            .reply()?;
        ensure!(
            pointer.status == GrabStatus::SUCCESS,
            "another program holds the pointer ({:?})",
            pointer.status
        );
        let keyboard = self
            .conn
            .grab_keyboard(
                false,
                self.root,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .reply()?;
        if keyboard.status != GrabStatus::SUCCESS {
            self.conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
            self.conn.flush()?;
            bail!("another program holds the keyboard ({:?})", keyboard.status);
        }
        Ok(())
    }

    /// Gives the pointer and the keyboard back.
    pub fn ungrab(&self) -> Result<()> {
        self.conn.ungrab_keyboard(x11rb::CURRENT_TIME)?;
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Moves the pointer without it counting as input, as parking it does.
    pub fn warp(&self, (x, y): (i32, i32)) -> Result<()> {
        let clamp = |value: i32| i16::try_from(value).unwrap_or(0);
        self.conn
            .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, clamp(x), clamp(y))?;
        self.conn.flush()?;
        Ok(())
    }

    /// The lock keys' state, from the keyboard's lights.
    pub fn locks(&self) -> Result<Locks> {
        let lights = self.conn.get_keyboard_control()?.reply()?.led_mask;
        Ok(Locks {
            caps: lights & 1 != 0,
            num: lights & 2 != 0,
            scroll: lights & 4 != 0,
        })
    }

    /// Grabs `hotkeys`, each a key and the modifiers held with it, on the whole screen, so that
    /// pressing one reaches mkc as [`Input::Key`] wherever the focus is. Replaces earlier
    /// grabs.
    pub fn grab_hotkeys(&self, hotkeys: &[(HidUsage, u16)]) -> Result<()> {
        self.conn
            .ungrab_key(xproto::Grab::ANY, self.root, xproto::ModMask::ANY)?;
        for &(key, modifiers) in hotkeys {
            let keycode = key
                .to_xkb()
                .and_then(|code| u8::try_from(code).ok())
                .with_context(|| format!("X has no key for {key:?}"))?;
            for locks in LOCK_MODIFIERS {
                self.conn.grab_key(
                    false,
                    self.root,
                    xproto::ModMask::from(modifiers | locks),
                    keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?;
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    /// Whether raw input from device `source` is mkc's own, through XTest.
    pub fn is_xtest(&self, source: u16) -> bool {
        self.xtest_devices.contains(&source)
    }

    /// The next event mkc acts on, if one is waiting; others are skipped.
    pub fn next_input(&self) -> Result<Option<Input>> {
        while let Some(event) = self.conn.poll_for_event()? {
            if let Event::RandrScreenChangeNotify(change) = &event {
                self.width.set(change.width);
                self.height.set(change.height);
            }
            if let Some(input) = translate(&event) {
                return Ok(Some(input));
            }
        }
        Ok(None)
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        let _ = self.ungrab();
    }
}

/// An X button for a pointer button.
fn x_button(button: PointerButton) -> Result<u8> {
    Ok(match button {
        PointerButton::Left => 1,
        PointerButton::Middle => 2,
        PointerButton::Right => 3,
        PointerButton::Back => 8,
        PointerButton::Forward => 9,
        // Buttons 6 and up follow the wheel's 4 to 7 and back and forward's 8 and 9.
        PointerButton::Other(number) => u8::try_from(number + 4)
            .ok()
            .filter(|button| *button >= 10)
            .with_context(|| format!("X has no button for button {number}"))?,
    })
}

/// The pointer button an X button is, if it is not the wheel.
pub fn pointer_button(button: u8) -> Option<PointerButton> {
    Some(match button {
        1 => PointerButton::Left,
        2 => PointerButton::Middle,
        3 => PointerButton::Right,
        8 => PointerButton::Back,
        9 => PointerButton::Forward,
        10.. => PointerButton::Other(u16::from(button) - 4),
        _ => return None,
    })
}

fn translate(event: &Event) -> Option<Input> {
    if Clipboard::wants(event) {
        return Some(Input::Clipboard(Box::new(event.clone())));
    }
    Some(match event {
        Event::XinputRawMotion(raw) => {
            let (dx, dy) = raw_axes(&raw.valuator_mask, &raw.axisvalues);
            Input::RawMotion {
                source: raw.sourceid,
                dx,
                dy,
            }
        }
        Event::XinputRawKeyPress(raw) => Input::RawPress {
            source: raw.sourceid,
        },
        Event::XinputRawButtonPress(raw) => Input::RawPress {
            source: raw.sourceid,
        },
        Event::MotionNotify(motion) => Input::Motion {
            x: i32::from(motion.root_x),
            y: i32::from(motion.root_y),
        },
        Event::KeyPress(key) => Input::Key {
            key: HidUsage::from_xkb(u32::from(key.detail))?,
            pressed: true,
            modifiers: u16::from(key.state) & HOTKEY_MODIFIERS,
        },
        Event::KeyRelease(key) => Input::Key {
            key: HidUsage::from_xkb(u32::from(key.detail))?,
            pressed: false,
            modifiers: u16::from(key.state) & HOTKEY_MODIFIERS,
        },
        Event::ButtonPress(button) => Input::Button {
            button: button.detail,
            pressed: true,
        },
        Event::ButtonRelease(button) => Input::Button {
            button: button.detail,
            pressed: false,
        },
        Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => Input::ScreensChanged,
        _ => return None,
    })
}

/// The x and y axes of a raw event: the first two valuators, where its mask has them.
fn raw_axes(mask: &[u32], values: &[xinput::Fp3232]) -> (f64, f64) {
    let mut axes = [0.0; 2];
    let mut next = values.iter();
    for (axis, slot) in axes.iter_mut().enumerate() {
        let set = mask.first().is_some_and(|bits| bits & (1 << axis) != 0);
        if set && let Some(value) = next.next() {
            *slot = f64::from(value.integral) + f64::from(value.frac) / 4_294_967_296.0;
        }
    }
    (axes[0], axes[1])
}

/// A 1×1 cursor with no visible pixel.
fn invisible_cursor(conn: &RustConnection, root: Window) -> Result<xproto::Cursor> {
    let pixmap = conn.generate_id()?;
    conn.create_pixmap(1, pixmap, root, 1, 1)?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, pixmap, &xproto::CreateGCAux::new().foreground(0))?;
    conn.poly_fill_rectangle(
        pixmap,
        gc,
        &[xproto::Rectangle {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }],
    )?;
    let cursor = conn.generate_id()?;
    conn.create_cursor(cursor, pixmap, pixmap, 0, 0, 0, 0, 0, 0, 0, 0)?;
    conn.free_gc(gc)?;
    conn.free_pixmap(pixmap)?;
    conn.flush()?;
    Ok(cursor)
}

/// The slave devices XTest adds, whose input is injected.
fn xtest_devices(conn: &RustConnection) -> Result<Vec<u16>> {
    let devices = conn
        .xinput_xi_query_device(0u16)?
        .reply()
        .context("listing input devices")?;
    Ok(devices
        .infos
        .iter()
        .filter(|device| String::from_utf8_lossy(&device.name).contains("XTEST"))
        .map(|device| device.deviceid)
        .collect())
}

#[cfg(test)]
mod tests {
    use mkc_core::input::PointerButton;

    use super::{pointer_button, raw_axes, x_button};

    #[test]
    fn buttons_map_both_ways_around_the_wheel() {
        for button in [
            PointerButton::Left,
            PointerButton::Middle,
            PointerButton::Right,
            PointerButton::Back,
            PointerButton::Forward,
            PointerButton::Other(6),
        ] {
            let x = x_button(button).unwrap();
            assert!(!(4..=7).contains(&x), "{button:?} is not a wheel button");
            assert_eq!(pointer_button(x), Some(button));
        }
        assert_eq!(pointer_button(4), None);
    }

    #[test]
    fn raw_axes_follow_the_valuator_mask() {
        use x11rb::protocol::xinput::Fp3232;
        let half = Fp3232 {
            integral: 2,
            frac: 1 << 31,
        };
        let minus_one = Fp3232 {
            integral: -1,
            frac: 0,
        };
        assert_eq!(raw_axes(&[0b11], &[half, minus_one]), (2.5, -1.0));
        // Only y moved: its value comes first.
        assert_eq!(raw_axes(&[0b10], &[minus_one]), (0.0, -1.0));
        assert_eq!(raw_axes(&[], &[]), (0.0, 0.0));
    }
}
