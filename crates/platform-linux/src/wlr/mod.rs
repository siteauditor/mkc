//! wlroots desktops (Sway, Hyprland, niri, labwc, river, Wayfire), which offer no input portals
//! but Wayland protocols of their own, as lan-mouse uses them.
//!
//! - **Injection**: a virtual pointer and a virtual keyboard. The keyboard reuses the keymap the
//!   compositor gave this client's own keyboard, and mkc sends its modifier state, which
//!   wlroots expects from the client. The pointer is placed by absolute position.
//! - **Edges**: a one-pixel layer surface on the overlay layer along each stretch of a watched
//!   edge. The pointer touching one reaches the edge.
//! - **Capture**: the pointer is locked to that surface and its relative motion read, the
//!   surface takes the keyboard exclusively, and the compositor's shortcuts are inhibited.
//!
//! - **Clipboard**: wlr-data-control, lazy both ways, in [`clipboard`].
//!
//! Nothing tells this machine's own mouse apart from mkc's here, so taking control back takes
//! the release keys on the controlling machine.

use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use mkc_core::input::PointerButton;
use mkc_core::layout::{Desktop, Edge, Rect};
use mkc_proto::HidUsage;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_keyboard, wl_keyboard::WlKeyboard,
    wl_output, wl_output::WlOutput, wl_pointer, wl_pointer::WlPointer, wl_registry, wl_seat,
    wl_seat::WlSeat, wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1,
    zwp_locked_pointer_v1::ZwpLockedPointerV1,
    zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1, zwp_relative_pointer_v1,
    zwp_relative_pointer_v1::ZwpRelativePointerV1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1, zxdg_output_v1::ZxdgOutputV1,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::ei::{button_from_evdev, button_to_evdev};

mod clipboard;
mod keymap;

use keymap::ModifierMap;
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;

/// What the compositor reports that mkc acts on.
#[derive(Debug, Clone, PartialEq)]
pub enum WlrEvent {
    /// The pointer reached a watched edge, at (`x`, `y`) on the desktop.
    Reached { edge: Edge, x: f64, y: f64 },
    /// While captured: relative motion, accelerated.
    Motion { dx: f64, dy: f64 },
    /// While captured: a button changed state.
    Button {
        button: PointerButton,
        pressed: bool,
    },
    /// While captured: wheel notches, in 120ths.
    Wheel { x120: i32, y120: i32 },
    /// While captured: smooth scrolling, in pixels.
    Scroll { dx: f64, dy: f64 },
    /// While captured: smooth scrolling stopped on these axes.
    ScrollStop { x: bool, y: bool },
    /// While captured: a key changed state.
    Key { key: HidUsage, pressed: bool },
    /// The compositor ended the capture: the lock or the keyboard went elsewhere.
    CaptureLost,
    /// Monitors came, went or changed: [`Wlr::monitors`] tells how they are now.
    OutputsChanged,
    /// Another client changed the clipboard, which can be read in `formats`: none when it holds
    /// nothing mkc shares, or a secret.
    ClipboardChanged { token: u64, formats: Vec<String> },
    /// A read of the clipboard finished.
    ClipboardRead {
        read: u32,
        data: std::result::Result<Vec<u8>, String>,
    },
    /// A client pastes mkc's offer in the wire `format`.
    PasteWanted { paste: u64, format: String },
}

/// While the pointer pushes on against an edge, the push is reported again this often.
const REACHED_AGAIN: std::time::Duration = std::time::Duration::from_millis(150);

/// A monitor, as xdg-output places it on the desktop.
#[derive(Debug, Default)]
struct Output {
    /// The compositor's name for it, which its removal names.
    global: u32,
    output: Option<WlOutput>,
    /// Kept for its events.
    _xdg: Option<ZxdgOutputV1>,
    rect: Rect,
    /// Its mode and position, for compositors without xdg-output.
    fallback: Rect,
}

/// A strip along part of a watched edge.
struct Strip {
    edge: Edge,
    rect: Rect,
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
}

/// The compositor's state as mkc follows it, and its events not yet taken.
pub struct State {
    shm: WlShm,
    /// What devices the seat has.
    capabilities: wl_seat::Capability,
    outputs: Vec<Output>,
    /// For placing monitors plugged in later.
    xdg_outputs: Option<ZxdgOutputManagerV1>,
    /// Whether a monitor came, went or changed since the last dispatch.
    outputs_changed: bool,
    keyboard_map: Option<(OwnedFd, u32)>,
    modifiers: ModifierMap,
    strips: Vec<Strip>,
    /// The strip the pointer is on, and the serial of its arrival.
    on_strip: Option<(WlSurface, u32)>,
    /// The surface holding the capture.
    capturing: Option<WlSurface>,
    /// Axis events gathered until the frame ends: smooth (x, y), notches (x, y), stops.
    axis: ([f64; 2], [i32; 2], [bool; 2]),
    clipboard: Option<clipboard::Clipboard>,
    pending: Vec<WlrEvent>,
    /// Where the pointer met a strip, and when that was last reported: pushing on against the
    /// edge, it does not move, but the push is reported again now and then.
    reached: Option<(Edge, f64, f64, Instant)>,
}

/// A connection to a wlroots compositor.
pub struct Wlr {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    compositor: WlCompositor,
    seat: WlSeat,
    layer_shell: ZwlrLayerShellV1,
    constraints: ZwpPointerConstraintsV1,
    inhibitors: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    pointer: WlPointer,
    _relative: ZwpRelativePointerV1,
    _keyboard: WlKeyboard,
    virtual_pointer: ZwlrVirtualPointerV1,
    virtual_keyboard: ZwpVirtualKeyboardV1,
    locked: Option<ZwpLockedPointerV1>,
    inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    /// Modifier masks held down, and locked, for the virtual keyboard.
    depressed: u32,
    locked_mods: u32,
    started: Instant,
}

impl Wlr {
    /// Whether the compositor `$WAYLAND_DISPLAY` names offers what this backend needs.
    pub fn available() -> bool {
        let Ok(conn) = Connection::connect_to_env() else {
            return false;
        };
        let Ok((globals, _queue)) = registry_queue_init::<Probe>(&conn) else {
            return false;
        };
        has_globals(&globals)
    }

    /// Connects to the compositor `display` names, a socket in `$XDG_RUNTIME_DIR`, or else to
    /// `$WAYLAND_DISPLAY`'s.
    pub fn connect(display: Option<&str>) -> Result<Self> {
        let conn = match display {
            Some(name) => {
                let runtime =
                    std::env::var_os("XDG_RUNTIME_DIR").context("$XDG_RUNTIME_DIR is not set")?;
                let socket = UnixStream::connect(PathBuf::from(runtime).join(name))
                    .with_context(|| format!("connecting to Wayland display {name}"))?;
                Connection::from_socket(socket)?
            }
            None => Connection::connect_to_env().context("connecting to the Wayland compositor")?,
        };
        let (globals, mut queue) =
            registry_queue_init::<State>(&conn).context("listing the compositor's interfaces")?;
        if !has_globals(&globals) {
            bail!(
                "the compositor lacks the wlroots protocols mkc needs: virtual pointer and \
                 keyboard, layer shell and pointer constraints"
            );
        }
        let qh = queue.handle();
        let bind_err = |name: &'static str| move |err| anyhow!("binding {name}: {err}");
        let compositor: WlCompositor = globals
            .bind(&qh, 4..=6, ())
            .map_err(bind_err("wl_compositor"))?;
        let shm: WlShm = globals.bind(&qh, 1..=1, ()).map_err(bind_err("wl_shm"))?;
        let seat: WlSeat = globals.bind(&qh, 5..=8, ()).map_err(bind_err("wl_seat"))?;
        let layer_shell: ZwlrLayerShellV1 = globals
            .bind(&qh, 3..=4, ())
            .map_err(bind_err("layer shell"))?;
        let constraints: ZwpPointerConstraintsV1 = globals
            .bind(&qh, 1..=1, ())
            .map_err(bind_err("pointer constraints"))?;
        let relative_manager: ZwpRelativePointerManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .map_err(bind_err("relative pointer"))?;
        let inhibitors: Option<ZwpKeyboardShortcutsInhibitManagerV1> =
            globals.bind(&qh, 1..=1, ()).ok();
        let pointers: ZwlrVirtualPointerManagerV1 = globals
            .bind(&qh, 1..=2, ())
            .map_err(bind_err("virtual pointer"))?;
        let keyboards: ZwpVirtualKeyboardManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .map_err(bind_err("virtual keyboard"))?;
        let xdg_outputs: Option<ZxdgOutputManagerV1> = globals.bind(&qh, 2..=3, ()).ok();

        let mut state = State {
            shm,
            capabilities: wl_seat::Capability::empty(),
            outputs: Vec::new(),
            xdg_outputs: xdg_outputs.clone(),
            outputs_changed: false,
            keyboard_map: None,
            modifiers: ModifierMap::default(),
            strips: Vec::new(),
            on_strip: None,
            capturing: None,
            axis: ([0.0; 2], [0; 2], [false; 2]),
            clipboard: None,
            pending: Vec::new(),
            reached: None,
        };
        if let Ok(manager) = globals.bind::<ZwlrDataControlManagerV1, _, _>(&qh, 1..=2, ()) {
            state.clipboard = Some(clipboard::Clipboard::new(manager, &seat, &qh));
        }
        // Every monitor, with its place on the desktop.
        let outputs: Vec<u32> = globals.contents().with_list(|list| {
            list.iter()
                .filter(|global| global.interface == "wl_output")
                .map(|global| global.name)
                .collect()
        });
        for name in outputs {
            state.add_output(globals.registry(), name, &qh);
        }
        // A pointer or keyboard asked for before the seat has one stays inert for good, so the
        // virtual devices come first where the seat lacks real ones.
        let virtual_pointer = pointers.create_virtual_pointer(Some(&seat), &qh, ());
        queue.roundtrip(&mut state)?;
        let virtual_keyboard = keyboards.create_virtual_keyboard(&seat, &qh, ());
        let keyboard = if state.capabilities.contains(wl_seat::Capability::Keyboard) {
            // The virtual keyboard types with the keymap the compositor gives this client.
            let keyboard = seat.get_keyboard(&qh, ());
            queue.roundtrip(&mut state)?;
            let (map, size) = state
                .keyboard_map
                .take()
                .context("the compositor sent no keymap")?;
            virtual_keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1.into(), map.as_fd(), size);
            keyboard
        } else {
            let (map, size) = standard_keymap()?;
            virtual_keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1.into(), map.as_fd(), size);
            state.modifiers = ModifierMap::standard();
            queue.roundtrip(&mut state)?;
            seat.get_keyboard(&qh, ())
        };
        let pointer = seat.get_pointer(&qh, ());
        let relative = relative_manager.get_relative_pointer(&pointer, &qh, ());
        queue.roundtrip(&mut state)?;
        conn.flush()?;
        // The monitors as found are the start, not a change.
        state.outputs_changed = false;
        Ok(Self {
            conn,
            queue,
            state,
            compositor,
            seat,
            layer_shell,
            constraints,
            inhibitors,
            pointer,
            _relative: relative,
            _keyboard: keyboard,
            virtual_pointer,
            virtual_keyboard,
            locked: None,
            inhibitor: None,
            depressed: 0,
            locked_mods: 0,
            started: Instant::now(),
        })
    }

    /// The connection's socket, to wait on for events.
    pub fn fd(&self) -> RawFd {
        self.conn.as_fd().as_raw_fd()
    }

    /// The monitors, on the desktop's logical coordinates.
    pub fn monitors(&self) -> Vec<Rect> {
        self.state
            .outputs
            .iter()
            .map(|output| {
                if output.rect.width > 0 {
                    output.rect
                } else {
                    output.fallback
                }
            })
            .filter(|rect| rect.width > 0 && rect.height > 0)
            .collect()
    }

    /// Reads what the compositor sent, if anything, and returns the events mkc acts on.
    pub fn dispatch(&mut self) -> Result<Vec<WlrEvent>> {
        if let Some(guard) = self.conn.prepare_read() {
            // Nothing to read is no error: the socket was only woken.
            let _ = guard.read();
        }
        self.queue.dispatch_pending(&mut self.state)?;
        self.conn.flush()?;
        if let Some(clipboard) = &self.state.clipboard {
            self.state.pending.extend(clipboard.finished());
        }
        if std::mem::take(&mut self.state.outputs_changed) {
            self.state.pending.push(WlrEvent::OutputsChanged);
        }
        Ok(std::mem::take(&mut self.state.pending))
    }

    /// Whether the compositor lets mkc follow and set the clipboard.
    pub fn has_clipboard(&self) -> bool {
        self.state.clipboard.is_some()
    }

    /// Puts a peer's copy in `formats` on the clipboard, served when pasted.
    pub fn offer_clipboard(&mut self, formats: Vec<String>) -> Result<()> {
        let qh = self.queue.handle();
        if let Some(clipboard) = &mut self.state.clipboard {
            clipboard.offer(&qh, formats);
        }
        self.flush()
    }

    /// Reads another client's copy for a peer; the answer comes as
    /// [`WlrEvent::ClipboardRead`].
    pub fn read_clipboard(
        &mut self,
        read: u32,
        token: u64,
        format: &str,
        limit: usize,
    ) -> Result<()> {
        if let Some(clipboard) = &self.state.clipboard {
            clipboard.read(read, token, format, limit);
        }
        self.flush()
    }

    /// Answers paste `paste` with the peer's data, or fails it.
    pub fn paste(&mut self, paste: u64, data: Option<Vec<u8>>) {
        if let Some(clipboard) = &mut self.state.clipboard {
            clipboard.paste(paste, data);
        }
    }

    /// Moves the pointer by (`dx`, `dy`), as a mouse would.
    pub fn nudge(&self, dx: f64, dy: f64) -> Result<()> {
        self.virtual_pointer.motion(self.time(), dx, dy);
        self.virtual_pointer.frame();
        self.flush()
    }

    /// Sends what was queued.
    pub fn flush(&self) -> Result<()> {
        self.conn.flush()?;
        Ok(())
    }

    fn time(&self) -> u32 {
        u32::try_from(self.started.elapsed().as_millis() & u128::from(u32::MAX)).unwrap_or(0)
    }

    /// Moves the pointer to (`x`, `y`) on the desktop.
    pub fn place(&self, desktop: &Desktop, (x, y): (f64, f64)) -> Result<()> {
        let bounds = bounds(desktop);
        let (x, y) = (x - f64::from(bounds.x), y - f64::from(bounds.y));
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a point on the desktop"
        )]
        let (x, y) = (x.max(0.0).round() as u32, y.max(0.0).round() as u32);
        self.virtual_pointer.motion_absolute(
            self.time(),
            x,
            y,
            u32::try_from(bounds.width).unwrap_or(1),
            u32::try_from(bounds.height).unwrap_or(1),
        );
        self.virtual_pointer.frame();
        self.flush()
    }

    pub fn button(&self, button: PointerButton, pressed: bool) -> Result<()> {
        let code = button_to_evdev(button).with_context(|| format!("{button:?} has no code"))?;
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        self.virtual_pointer.button(self.time(), code, state);
        self.virtual_pointer.frame();
        self.flush()
    }

    /// Turns the wheel, in 120ths of a notch: down or right when positive.
    pub fn wheel(&self, x120: i32, y120: i32) -> Result<()> {
        self.virtual_pointer
            .axis_source(wl_pointer::AxisSource::Wheel);
        for (axis, value) in [
            (wl_pointer::Axis::HorizontalScroll, x120),
            (wl_pointer::Axis::VerticalScroll, y120),
        ] {
            if value != 0 {
                // A notch scrolls 15 pixels, as libinput reports wheels.
                self.virtual_pointer.axis_discrete(
                    self.time(),
                    axis,
                    f64::from(value) * 15.0 / 120.0,
                    value / 120,
                );
            }
        }
        self.virtual_pointer.frame();
        self.flush()
    }

    /// Scrolls smoothly, in pixels, as a touchpad does.
    pub fn scroll(&self, dx: f64, dy: f64) -> Result<()> {
        self.virtual_pointer
            .axis_source(wl_pointer::AxisSource::Finger);
        for (axis, value) in [
            (wl_pointer::Axis::HorizontalScroll, dx),
            (wl_pointer::Axis::VerticalScroll, dy),
        ] {
            if value != 0.0 {
                self.virtual_pointer.axis(self.time(), axis, value);
            }
        }
        self.virtual_pointer.frame();
        self.flush()
    }

    /// Ends smooth scrolling on the flagged axes.
    pub fn scroll_stop(&self, x: bool, y: bool) -> Result<()> {
        self.virtual_pointer
            .axis_source(wl_pointer::AxisSource::Finger);
        for (axis, stop) in [
            (wl_pointer::Axis::HorizontalScroll, x),
            (wl_pointer::Axis::VerticalScroll, y),
        ] {
            if stop {
                self.virtual_pointer.axis_stop(self.time(), axis);
            }
        }
        self.virtual_pointer.frame();
        self.flush()
    }

    /// Presses or releases `key`, keeping the modifier state the compositor needs.
    pub fn key(&mut self, key: HidUsage, pressed: bool) -> Result<()> {
        let evdev = key
            .to_evdev()
            .with_context(|| format!("{key:?} has no code"))?;
        let mask = self.state.modifiers.mask(u32::from(evdev) + 8);
        let state = u32::from(pressed);
        self.virtual_keyboard
            .key(self.time(), u32::from(evdev), state);
        if mask != 0 {
            if key == HidUsage::CAPS_LOCK || key == HidUsage::NUM_LOCK {
                if pressed {
                    self.locked_mods ^= mask;
                }
            } else if pressed {
                self.depressed |= mask;
            } else {
                self.depressed &= !mask;
            }
            self.virtual_keyboard
                .modifiers(self.depressed, 0, self.locked_mods, 0);
        }
        self.flush()
    }

    /// Sets the lock keys, which a virtual keyboard keeps for itself.
    pub fn set_locks(&mut self, caps: bool, num: bool) -> Result<()> {
        for (key, on) in [(HidUsage::CAPS_LOCK, caps), (HidUsage::NUM_LOCK, num)] {
            let mask = key
                .to_evdev()
                .map_or(0, |code| self.state.modifiers.mask(u32::from(code) + 8));
            if on {
                self.locked_mods |= mask;
            } else {
                self.locked_mods &= !mask;
            }
        }
        self.virtual_keyboard
            .modifiers(self.depressed, 0, self.locked_mods, 0);
        self.flush()
    }

    /// Places strips along `edges` of `desktop`, replacing those along other edges.
    pub fn watch(&mut self, desktop: &Desktop, edges: &[Edge]) -> Result<()> {
        let qh = self.queue.handle();
        let state = &mut self.state;
        state.strips.retain(|strip| {
            let keep = edges.contains(&strip.edge);
            if !keep {
                strip.layer.destroy();
                strip.surface.destroy();
            }
            keep
        });
        for &edge in edges {
            if state.strips.iter().any(|strip| strip.edge == edge) {
                continue;
            }
            for stretch in desktop.stretches(edge) {
                let rect = match edge {
                    Edge::Left | Edge::Right => {
                        Rect::new(stretch.line, stretch.start, 1, stretch.end - stretch.start)
                    }
                    Edge::Top | Edge::Bottom => {
                        Rect::new(stretch.start, stretch.line, stretch.end - stretch.start, 1)
                    }
                };
                let Some(output) = state
                    .outputs
                    .iter()
                    .find(|output| contains(output_rect(output), rect))
                else {
                    continue;
                };
                let monitor = output_rect(output);
                let surface = self.compositor.create_surface(&qh, ());
                let layer = self.layer_shell.get_layer_surface(
                    &surface,
                    output.output.as_ref(),
                    Layer::Overlay,
                    "mkc".into(),
                    &qh,
                    (),
                );
                let (anchor, margin) = match edge {
                    Edge::Left => (Anchor::Left | Anchor::Top, rect.y - monitor.y),
                    Edge::Right => (Anchor::Right | Anchor::Top, rect.y - monitor.y),
                    Edge::Top => (Anchor::Top | Anchor::Left, rect.x - monitor.x),
                    Edge::Bottom => (Anchor::Bottom | Anchor::Left, rect.x - monitor.x),
                };
                layer.set_anchor(anchor);
                match edge {
                    Edge::Left | Edge::Right => layer.set_margin(margin, 0, 0, 0),
                    Edge::Top | Edge::Bottom => layer.set_margin(0, 0, 0, margin),
                }
                layer.set_size(
                    u32::try_from(rect.width).unwrap_or(1),
                    u32::try_from(rect.height).unwrap_or(1),
                );
                // Over panels, without pushing them aside.
                layer.set_exclusive_zone(-1);
                layer.set_keyboard_interactivity(KeyboardInteractivity::None);
                surface.commit();
                state.strips.push(Strip {
                    edge,
                    rect,
                    surface,
                    layer,
                });
            }
        }
        self.flush()
    }

    /// Takes the pointer and the keyboard, on the strip the pointer is on.
    pub fn capture(&mut self) -> Result<()> {
        let qh = self.queue.handle();
        let (surface, serial) = self
            .state
            .on_strip
            .clone()
            .context("the pointer left the edge before the capture began")?;
        let strip = self
            .state
            .strips
            .iter()
            .find(|strip| strip.surface == surface)
            .context("the edge is no longer watched")?;
        self.locked = Some(self.constraints.lock_pointer(
            &surface,
            &self.pointer,
            None,
            Lifetime::Persistent,
            &qh,
            (),
        ));
        // Hidden while it is on another machine.
        self.pointer.set_cursor(serial, None, 0, 0);
        strip
            .layer
            .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        strip.surface.commit();
        self.inhibitor = self
            .inhibitors
            .as_ref()
            .map(|manager| manager.inhibit_shortcuts(&surface, &self.seat, &qh, ()));
        self.state.capturing = Some(surface);
        self.flush()
    }

    /// Gives the pointer and the keyboard back.
    pub fn release(&mut self) -> Result<()> {
        if let Some(locked) = self.locked.take() {
            locked.destroy();
        }
        if let Some(inhibitor) = self.inhibitor.take() {
            inhibitor.destroy();
        }
        if let Some(surface) = self.state.capturing.take()
            && let Some(strip) = self
                .state
                .strips
                .iter()
                .find(|strip| strip.surface == surface)
        {
            strip
                .layer
                .set_keyboard_interactivity(KeyboardInteractivity::None);
            strip.surface.commit();
        }
        self.flush()
    }
}

/// The rectangle around every monitor, which absolute motion spans.
fn bounds(desktop: &Desktop) -> Rect {
    let monitors = desktop.monitors();
    let left = monitors.iter().map(|m| m.x).min().unwrap_or(0);
    let top = monitors.iter().map(|m| m.y).min().unwrap_or(0);
    let right = monitors.iter().map(Rect::right).max().unwrap_or(1);
    let bottom = monitors.iter().map(Rect::bottom).max().unwrap_or(1);
    Rect::new(left, top, right - left, bottom - top)
}

fn output_rect(output: &Output) -> Rect {
    if output.rect.width > 0 {
        output.rect
    } else {
        output.fallback
    }
}

fn contains(outer: Rect, inner: Rect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

/// Whether the compositor offers every protocol the backend needs.
fn has_globals(globals: &GlobalList) -> bool {
    let needed = [
        "zwlr_virtual_pointer_manager_v1",
        "zwp_virtual_keyboard_manager_v1",
        "zwlr_layer_shell_v1",
        "zwp_pointer_constraints_v1",
        "zwp_relative_pointer_manager_v1",
    ];
    globals.contents().with_list(|list| {
        needed
            .iter()
            .all(|name| list.iter().any(|global| global.interface == *name))
    })
}

/// A keymap for a seat with no keyboard of its own: the standard PC keyboard with a US layout,
/// which the compositor completes from its XKB data.
fn standard_keymap() -> Result<(OwnedFd, u32)> {
    const KEYMAP: &str = "xkb_keymap {\n\
        \txkb_keycodes { include \"evdev+aliases(qwerty)\" };\n\
        \txkb_types { include \"complete\" };\n\
        \txkb_compat { include \"complete\" };\n\
        \txkb_symbols { include \"pc+us+inet(evdev)\" };\n\
        };\n\0";
    let fd = rustix::fs::memfd_create("mkc-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::io::write(&fd, KEYMAP.as_bytes())?;
    Ok((fd, u32::try_from(KEYMAP.len()).unwrap_or(0)))
}

/// A transparent buffer of `width` by `height` pixels.
fn transparent(shm: &WlShm, qh: &QueueHandle<State>, width: i32, height: i32) -> Result<WlBuffer> {
    let stride = width * 4;
    let size = usize::try_from(stride * height).context("a strip too large")?;
    let fd = rustix::fs::memfd_create("mkc-strip", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::fs::ftruncate(&fd, size as u64)?;
    let pool = shm.create_pool(fd.as_fd(), stride * height, qh, ());
    let buffer = pool.create_buffer(0, width, height, stride, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Ok(buffer)
}

/// The state for the availability probe, which reads only the globals.
struct Probe;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Probe {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl State {
    /// Follows the monitor the compositor names `global`, with its place on the desktop.
    fn add_output(
        &mut self,
        registry: &wl_registry::WlRegistry,
        global: u32,
        qh: &QueueHandle<Self>,
    ) {
        let output: WlOutput = registry.bind(global, 3, qh, global);
        let xdg = self
            .xdg_outputs
            .as_ref()
            .map(|manager| manager.get_xdg_output(&output, qh, global));
        self.outputs.push(Output {
            global,
            output: Some(output),
            _xdg: xdg,
            ..Output::default()
        });
        self.outputs_changed = true;
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // Monitors plugged in or unplugged while mkc runs.
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == "wl_output" => state.add_output(registry, name, qh),
            wl_registry::Event::GlobalRemove { name } => {
                let before = state.outputs.len();
                state.outputs.retain(|output| {
                    if output.global != name {
                        return true;
                    }
                    if let Some(xdg) = &output._xdg {
                        xdg.destroy();
                    }
                    if let Some(output) = &output.output {
                        output.release();
                    }
                    false
                });
                if state.outputs.len() != before {
                    state.outputs_changed = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state
            .outputs
            .iter_mut()
            .find(|output| output.global == *global)
        else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                output.fallback.x = x;
                output.fallback.y = y;
            }
            wl_output::Event::Mode { width, height, .. } => {
                output.fallback.width = width;
                output.fallback.height = height;
            }
            wl_output::Event::Done => state.outputs_changed = true,
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state
            .outputs
            .iter_mut()
            .find(|output| output.global == *global)
        else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                output.rect.x = x;
                output.rect.y = y;
                state.outputs_changed = true;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.rect.width = width;
                output.rect.height = height;
                state.outputs_changed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            state.capabilities = capabilities;
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    state.modifiers = read_keymap(&fd, size)
                        .map(|text| ModifierMap::parse(&text))
                        .unwrap_or_default();
                    state.keyboard_map = Some((fd, size));
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: pressed,
                ..
            } => {
                if state.capturing.is_some()
                    && let Ok(code) = u16::try_from(key)
                    && let Some(key) = HidUsage::from_evdev(code)
                {
                    state.pending.push(WlrEvent::Key {
                        key,
                        pressed: pressed == WEnum::Value(wl_keyboard::KeyState::Pressed),
                    });
                }
            }
            wl_keyboard::Event::Leave { surface, .. }
                if state.capturing.as_ref() == Some(&surface) =>
            {
                state.pending.push(WlrEvent::CaptureLost);
            }
            _ => {}
        }
    }
}

/// The keymap's text, from the memory the compositor shared.
fn read_keymap(fd: &OwnedFd, size: u32) -> Option<String> {
    let size = usize::try_from(size).ok()?;
    // SAFETY: the compositor shares `size` bytes of keymap, mapped read-only and private here,
    // and unmapped before the slice goes out of use.
    unsafe {
        let map = rustix::mm::mmap(
            std::ptr::null_mut(),
            size,
            rustix::mm::ProtFlags::READ,
            rustix::mm::MapFlags::PRIVATE,
            fd,
            0,
        )
        .ok()?;
        let bytes = std::slice::from_raw_parts(map.cast::<u8>(), size);
        let text = String::from_utf8_lossy(bytes)
            .trim_end_matches('\0')
            .to_owned();
        let _ = rustix::mm::munmap(map, size);
        Some(text)
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                let Some(strip) = state.strips.iter().find(|strip| strip.surface == surface) else {
                    return;
                };
                let (edge, rect) = (strip.edge, strip.rect);
                state.on_strip = Some((surface, serial));
                if state.capturing.is_none() {
                    let (x, y) = (f64::from(rect.x) + surface_x, f64::from(rect.y) + surface_y);
                    state.reached = Some((edge, x, y, Instant::now()));
                    state.pending.push(WlrEvent::Reached { edge, x, y });
                }
            }
            wl_pointer::Event::Leave { surface, .. } => {
                if state
                    .on_strip
                    .as_ref()
                    .is_some_and(|(on, _)| *on == surface)
                {
                    state.on_strip = None;
                    state.reached = None;
                }
            }
            wl_pointer::Event::Button {
                button,
                state: pressed,
                ..
            } => {
                if state.capturing.is_some()
                    && let Some(button) = button_from_evdev(button)
                {
                    state.pending.push(WlrEvent::Button {
                        button,
                        pressed: pressed == WEnum::Value(wl_pointer::ButtonState::Pressed),
                    });
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if let Some(index) = axis_index(axis) {
                    state.axis.0[index] += value;
                }
            }
            wl_pointer::Event::AxisValue120 { axis, value120 } => {
                if let Some(index) = axis_index(axis) {
                    state.axis.1[index] += value120;
                }
            }
            wl_pointer::Event::AxisStop { axis, .. } => {
                if let Some(index) = axis_index(axis) {
                    state.axis.2[index] = true;
                }
            }
            wl_pointer::Event::Frame => {
                let (smooth, notches, stops) = std::mem::take(&mut state.axis);
                if state.capturing.is_none() {
                    return;
                }
                if notches != [0, 0] {
                    state.pending.push(WlrEvent::Wheel {
                        x120: notches[0],
                        y120: notches[1],
                    });
                } else if smooth != [0.0, 0.0] {
                    state.pending.push(WlrEvent::Scroll {
                        dx: smooth[0],
                        dy: smooth[1],
                    });
                }
                if stops != [false, false] {
                    state.pending.push(WlrEvent::ScrollStop {
                        x: stops[0],
                        y: stops[1],
                    });
                }
            }
            _ => {}
        }
    }
}

fn axis_index(axis: WEnum<wl_pointer::Axis>) -> Option<usize> {
    match axis {
        WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(0),
        WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(1),
        _ => None,
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event else {
            return;
        };
        if state.capturing.is_some() {
            state.pending.push(WlrEvent::Motion { dx, dy });
            return;
        }
        // Pushing on against a strip's edge: the pointer stays, and the push is reported again.
        if let Some((edge, x, y, at)) = &mut state.reached
            && at.elapsed() >= REACHED_AGAIN
        {
            let outward = match edge {
                Edge::Left => dx < 0.0,
                Edge::Right => dx > 0.0,
                Edge::Top => dy < 0.0,
                Edge::Bottom => dy > 0.0,
            };
            if outward {
                *at = Instant::now();
                state.pending.push(WlrEvent::Reached {
                    edge: *edge,
                    x: *x,
                    y: *y,
                });
            }
        }
    }
}

impl Dispatch<ZwpLockedPointerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_locked_pointer_v1::Event::Unlocked) && state.capturing.is_some() {
            state.pending.push(WlrEvent::CaptureLost);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                let Some(strip) = state.strips.iter().find(|strip| strip.layer == *layer) else {
                    return;
                };
                let (width, height) = (
                    i32::try_from(width).unwrap_or(1).max(1),
                    i32::try_from(height).unwrap_or(1).max(1),
                );
                if let Ok(buffer) = transparent(&state.shm, qh, width, height) {
                    strip.surface.attach(Some(&buffer), 0, 0);
                    strip.surface.commit();
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.strips.retain(|strip| strip.layer != *layer);
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore ZwlrLayerShellV1);
delegate_noop!(State: ignore ZwpPointerConstraintsV1);
delegate_noop!(State: ignore ZwpRelativePointerManagerV1);
delegate_noop!(State: ignore ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(State: ignore ZwpKeyboardShortcutsInhibitorV1);
delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ignore ZwlrVirtualPointerV1);
delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ignore ZwpVirtualKeyboardV1);
delegate_noop!(State: ignore ZxdgOutputManagerV1);
