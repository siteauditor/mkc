//! The Linux desktop on X11, as Xfce, MATE, Cinnamon and older desktops run it, through
//! `mkc_platform_linux::x11`.
//!
//! One thread holds the X connection and carries out the engine's commands in order, waking also
//! when the X server has events. While another machine controls this one, mkc places the pointer
//! by absolute position on the monitors, so it always knows where the pointer is and when it
//! pushes past an outer edge. The clipboard is the CLIPBOARD selection, offered and read lazily
//! as on the other desktops.

use std::os::fd::{AsRawFd, RawFd};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mkc_core::input::{Held, InputEvent};
use mkc_core::layout::{Desktop, Edge, Travel, step_inside};
use mkc_platform_linux::x11::{self as xlib, Clipboard, ClipboardEvent, Input, X11};
use mkc_proto::HidUsage;
use mkc_proto::message::{Locks, Monitor};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use super::{Command, Event, Options, Platform, coalesce};

/// The monitors are looked at this often, besides when RandR reports a change.
const MONITOR_CHECK: Duration = Duration::from_secs(1);
/// Pushes against a watched edge are reported at most this often.
const EDGE_REPEAT: Duration = Duration::from_millis(300);
/// The X connection is read at least this often, in case a wake-up was missed.
const IDLE_READ: Duration = Duration::from_millis(100);
/// Smooth scrolling of this many pixels turns the wheel one notch, as on Windows.
const SMOOTH_PIXELS_PER_NOTCH: f64 = 48.0;

/// Starts the X11 backend on the X server `$DISPLAY` names.
pub async fn start(options: &Options) -> Result<Platform> {
    start_on(options, None).await
}

/// Starts the X11 backend on the X server `display`, or `$DISPLAY`'s.
async fn start_on(options: &Options, display: Option<String>) -> Result<Platform> {
    let (events, event_rx) = mpsc::unbounded_channel();
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready) = oneshot::channel();
    let (done_tx, done) = oneshot::channel();
    let capture = !options.receive_only;
    std::thread::Builder::new()
        .name("mkc-desktop".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => {
                    runtime.block_on(run(display, capture, command_rx, events, ready_tx));
                }
                Err(err) => {
                    let _ =
                        ready_tx.send(Err(anyhow::Error::from(err).context("starting a runtime")));
                }
            }
            let _ = done_tx.send(());
        })
        .context("starting the desktop thread")?;
    let monitors = ready.await.context("the desktop thread stopped")??;
    Ok(Platform {
        commands,
        events: event_rx,
        monitors,
        done,
    })
}

/// The X connection's socket, for tokio to wait on.
struct Socket(RawFd);

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

async fn run(
    display: Option<String>,
    capture: bool,
    mut commands: UnboundedReceiver<Command>,
    events: UnboundedSender<Event>,
    ready: oneshot::Sender<Result<Vec<Monitor>>>,
) {
    let opened = X11::connect_to(display.as_deref()).and_then(|x| {
        let desktop = Desktop::new(x.monitors()?).context("the X server reports no monitors")?;
        // SAFETY: the connection owns the socket and outlives this registration, which the end
        // of `run` drops first.
        let socket = unsafe { AsyncFd::register_with_interest(Socket(x.fd()), Interest::READABLE) }
            .map_err(|err| anyhow::anyhow!("waiting on the X connection: {err}"))?;
        x.watch_raw(true)?;
        Ok((x, desktop, socket))
    });
    let (x, desktop, socket) = match opened {
        Ok(opened) => opened,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let _ = ready.send(Ok(described(&desktop)));
    let clipboard = match Clipboard::new(&x) {
        Ok(clipboard) => Some(clipboard),
        Err(err) => {
            let _ = events.send(Event::Limitation(format!(
                "the clipboard is not shared: {err:#}"
            )));
            None
        }
    };
    let mut backend = Backend {
        x,
        clipboard,
        desktop,
        events,
        capture,
        watched: Vec::new(),
        pushed: None,
        park: None,
        receiving: false,
        local_reported: false,
        cursor: (0.0, 0.0),
        held: Held::default(),
        scroll: (0.0, 0.0),
        keys_down: Vec::new(),
        monitors_checked: Instant::now(),
        hotkeys: Vec::new(),
    };
    let mut idle = tokio::time::interval(IDLE_READ);
    loop {
        backend.read_events();
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                let mut next = None;
                let command = coalesce(command, &mut commands, &mut next);
                for command in std::iter::once(command).chain(next) {
                    if let Err(err) = backend.execute(command) {
                        backend.problem(format!("{err:#}"));
                    }
                }
            }
            ready = socket.readable() => {
                if let Ok(mut guard) = ready {
                    backend.read_events();
                    guard.clear_ready();
                }
            }
            _ = idle.tick() => {
                backend.clipboard_tick();
                // RandR reports most monitor changes, but not every desktop's own monitor
                // definitions: a look now and then catches those.
                if backend.monitors_checked.elapsed() >= MONITOR_CHECK {
                    backend.monitors_checked = Instant::now();
                    backend.screens_changed();
                }
            }
        }
    }
    // The engine has gone: leave nothing pressed or grabbed.
    let _ = backend.execute(Command::ReleaseAll);
    let _ = backend.x.ungrab();
    // Before the connection closes its socket.
    drop(socket);
    drop(backend);
}

struct Backend {
    x: X11,
    clipboard: Option<Clipboard>,
    desktop: Desktop,
    events: UnboundedSender<Event>,
    /// Whether this machine may capture at all.
    capture: bool,
    /// The edges that lead to connected peers.
    watched: Vec<Edge>,
    /// The edge last reported pushed, and when, so one push is reported once.
    pushed: Option<(Edge, Instant)>,
    /// While the pointer is on another machine: where it is parked, hidden.
    park: Option<(i32, i32)>,
    /// Whether another machine controls this one.
    receiving: bool,
    /// Whether this machine's own input has been reported since the crossing began.
    local_reported: bool,
    /// Where mkc has put the pointer while another machine controls this one.
    cursor: (f64, f64),
    held: Held,
    /// Scrolling not yet a whole notch, in 120ths of one.
    scroll: (f64, f64),
    /// Keys held while captured, so the server's repeats are not passed on: the other machine
    /// repeats a held key itself.
    keys_down: Vec<mkc_proto::HidUsage>,
    /// When the monitors were last looked at.
    monitors_checked: Instant,
    /// The hotkeys grabbed, each a key and its modifiers, by position.
    hotkeys: Vec<(mkc_proto::HidUsage, u16)>,
}

impl Backend {
    fn problem(&self, problem: String) {
        let _ = self.events.send(Event::Problem(problem));
    }

    fn send(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn read_events(&mut self) {
        loop {
            match self.x.next_input() {
                Ok(Some(input)) => self.input(input),
                Ok(None) => return,
                Err(err) => {
                    self.problem(format!("reading from the X server: {err:#}"));
                    return;
                }
            }
        }
    }

    /// Passes on what the clipboard reports.
    fn clipboard_events(&self, reported: Vec<ClipboardEvent>) {
        for event in reported {
            self.send(match event {
                ClipboardEvent::Changed { token, formats } => {
                    Event::ClipboardChanged { token, formats }
                }
                ClipboardEvent::Read { read, data } => Event::ClipboardRead { read, data },
                ClipboardEvent::PasteWanted { paste, format } => {
                    Event::PasteWanted { paste, format }
                }
                ClipboardEvent::Problem(problem) => Event::Problem(problem),
            });
        }
    }

    fn clipboard_tick(&mut self) {
        if let Some(clipboard) = &mut self.clipboard {
            let reported = clipboard.tick(&self.x);
            self.clipboard_events(reported);
        }
    }

    fn input(&mut self, input: Input) {
        match input {
            Input::Clipboard(event) => {
                if let Some(clipboard) = &mut self.clipboard {
                    let reported = clipboard.handle(&self.x, &event);
                    self.clipboard_events(reported);
                }
            }
            Input::RawMotion { source, dx, dy } => {
                if self.receiving {
                    self.maybe_local(source);
                } else if self.park.is_none() {
                    self.watch_edges(dx, dy);
                }
            }
            Input::RawPress { source } => {
                if self.receiving {
                    self.maybe_local(source);
                }
            }
            Input::Motion { x, y } => {
                let Some(park) = self.park else { return };
                let (dx, dy) = (x - park.0, y - park.1);
                if (dx, dy) == (0, 0) {
                    return;
                }
                // Back to the parking point, so the pointer never meets an edge while away.
                if let Err(err) = self.x.warp(park) {
                    self.problem(format!("parking the pointer: {err:#}"));
                }
                self.send(Event::Input(InputEvent::PointerMotion {
                    dx: f64::from(dx),
                    dy: f64::from(dy),
                }));
            }
            Input::Key {
                key,
                pressed,
                modifiers,
            } => {
                if self.park.is_none() {
                    // Not captured: only a grabbed hotkey reaches mkc. One that another
                    // machine typed here is that machine's to act on, not this one's.
                    if pressed
                        && !self.receiving
                        && let Some(index) = self
                            .hotkeys
                            .iter()
                            .position(|hotkey| *hotkey == (key, modifiers))
                    {
                        self.send(Event::Hotkey(index));
                    }
                    return;
                }
                if pressed {
                    if self.keys_down.contains(&key) {
                        return;
                    }
                    self.keys_down.push(key);
                } else {
                    self.keys_down.retain(|down| *down != key);
                }
                self.send(Event::Input(InputEvent::Key { key, pressed }));
            }
            Input::ScreensChanged => self.screens_changed(),
            Input::Button { button, pressed } => {
                if self.park.is_none() {
                    return;
                }
                let event = match (button, pressed) {
                    (4..=7, false) => return,
                    (4, true) => InputEvent::ScrollDiscrete {
                        x120: 0,
                        y120: -120,
                    },
                    (5, true) => InputEvent::ScrollDiscrete { x120: 0, y120: 120 },
                    (6, true) => InputEvent::ScrollDiscrete {
                        x120: -120,
                        y120: 0,
                    },
                    (7, true) => InputEvent::ScrollDiscrete { x120: 120, y120: 0 },
                    _ => match xlib::pointer_button(button) {
                        Some(button) => InputEvent::Button { button, pressed },
                        None => return,
                    },
                };
                self.send(Event::Input(event));
            }
        }
    }

    /// Monitors changed: the edges move with them.
    fn screens_changed(&mut self) {
        match self.x.monitors().map(Desktop::new) {
            Ok(Some(desktop)) => {
                if desktop.monitors() != self.desktop.monitors() {
                    self.desktop = desktop;
                    self.send(Event::Monitors(described(&self.desktop)));
                }
            }
            Ok(None) => self.problem("the X server reports no monitors".into()),
            Err(err) => self.problem(format!("reading the monitors: {err:#}")),
        }
    }

    /// This machine's own input, rather than mkc's through XTest, takes control back.
    fn maybe_local(&mut self, source: u16) {
        if !self.x.is_xtest(source) && !self.local_reported {
            self.local_reported = true;
            self.send(Event::LocalInput);
        }
    }

    /// Reports the pointer pushing outward on a watched edge.
    fn watch_edges(&mut self, dx: f64, dy: f64) {
        if self.watched.is_empty() {
            return;
        }
        // A drag, or a menu holding the pointer, keeps it here: the capture would fail.
        let Ok(((x, y), held)) = self.x.pointer_and_buttons() else {
            return;
        };
        if held {
            return;
        }
        for &edge in &self.watched {
            let pushing = match edge {
                Edge::Left => dx < 0.0,
                Edge::Right => dx > 0.0,
                Edge::Top => dy < 0.0,
                Edge::Bottom => dy > 0.0,
            };
            let (across, along) = match edge {
                Edge::Left | Edge::Right => (x, y),
                Edge::Top | Edge::Bottom => (y, x),
            };
            let on_edge = self.desktop.stretches(edge).iter().any(|stretch| {
                stretch.line == across && (stretch.start..stretch.end).contains(&along)
            });
            if !pushing || !on_edge {
                continue;
            }
            if self
                .pushed
                .is_some_and(|(last, at)| last == edge && at.elapsed() < EDGE_REPEAT)
            {
                return;
            }
            self.pushed = Some((edge, Instant::now()));
            let fraction = self
                .desktop
                .fraction_along(edge, (f64::from(x), f64::from(y)));
            self.send(Event::EdgeHit {
                edge,
                fraction,
                locks: self.x.locks().ok(),
            });
            return;
        }
    }

    fn execute(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Hotkeys(chords) => {
                self.hotkeys = chords.iter().map(|chord| x11_hotkey(&chord.keys)).collect();
                self.x.grab_hotkeys(&self.hotkeys)?;
            }
            Command::Watch(edges) => self.watched = edges,
            Command::Edges(_) | Command::Decline { .. } => {}
            Command::Capture { .. } => {
                if !self.capture {
                    return Ok(());
                }
                let (x, y) = self.x.pointer()?;
                let park = self
                    .desktop
                    .monitor_at((f64::from(x), f64::from(y)))
                    .center();
                if let Err(err) = self.x.grab() {
                    // Without the grab the pointer stays here, and the engine hears so.
                    self.send(Event::CaptureEnded);
                    return Err(err.context("capturing the pointer and keyboard"));
                }
                self.x.warp(park)?;
                self.park = Some(park);
                self.keys_down.clear();
            }
            Command::Uncapture { edge, fraction } => {
                self.park = None;
                self.keys_down.clear();
                self.x.ungrab()?;
                self.x
                    .warp(step_inside(self.desktop.point_on(edge, fraction), edge))?;
            }
            Command::Enter {
                edge,
                fraction,
                keys,
                buttons,
                locks,
            } => {
                let point = step_inside(self.desktop.point_on(edge, fraction), edge);
                self.cursor = (f64::from(point.0), f64::from(point.1));
                self.x.place(point)?;
                self.receiving = true;
                self.local_reported = false;
                if let Some(locks) = locks {
                    self.match_locks(locks)?;
                }
                for key in keys {
                    self.inject(InputEvent::Key { key, pressed: true })?;
                }
                for button in buttons {
                    self.inject(InputEvent::Button {
                        button,
                        pressed: true,
                    })?;
                }
            }
            Command::Inject(event) => self.inject(event)?,
            Command::Leave => self.receiving = false,
            Command::ReleaseAll => {
                for release in self.held.releases() {
                    self.inject(release)?;
                }
            }
            Command::OfferClipboard(formats) => {
                if let Some(clipboard) = &mut self.clipboard {
                    clipboard
                        .offer(&self.x, formats)
                        .context("offering a peer's copy")?;
                }
            }
            Command::ReadClipboard {
                read,
                token,
                format,
                limit,
            } => match &mut self.clipboard {
                Some(clipboard) => {
                    let reported = clipboard.read(&self.x, read, token, &format, limit);
                    self.clipboard_events(reported);
                }
                None => self.send(Event::ClipboardRead {
                    read,
                    data: Err("the clipboard is not shared here".into()),
                }),
            },
            Command::Paste { paste, data } => {
                if let Some(clipboard) = &mut self.clipboard {
                    clipboard.paste(&self.x, paste, data)?;
                }
            }
        }
        Ok(())
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        self.held.record(&event);
        match event {
            InputEvent::PointerMotion { dx, dy } => {
                match self.desktop.travel(self.cursor, dx, dy) {
                    Travel::Moved(to) => {
                        self.cursor = to;
                        self.x.place(rounded(to))?;
                    }
                    Travel::Exited { edge, at } => {
                        self.cursor = at;
                        self.x.place(rounded(at))?;
                        self.send(Event::PointerExit {
                            edge,
                            fraction: self.desktop.fraction_along(edge, at),
                        });
                    }
                }
            }
            InputEvent::Button { button, pressed } => self.x.button(button, pressed)?,
            InputEvent::Key { key, pressed } => self.x.key(key, pressed)?,
            InputEvent::ScrollDiscrete { x120, y120 } => {
                self.wheel(f64::from(x120), f64::from(y120))?;
            }
            InputEvent::ScrollSmooth { dx, dy } => self.wheel(
                dx * 120.0 / SMOOTH_PIXELS_PER_NOTCH,
                dy * 120.0 / SMOOTH_PIXELS_PER_NOTCH,
            )?,
            InputEvent::ScrollStop { x, y } => {
                if x {
                    self.scroll.0 = 0.0;
                }
                if y {
                    self.scroll.1 = 0.0;
                }
            }
        }
        Ok(())
    }

    /// Turns the wheel by whole notches, keeping what is left over for the next turn.
    fn wheel(&mut self, x120: f64, y120: f64) -> Result<()> {
        self.scroll.0 += x120;
        self.scroll.1 += y120;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "whole notches, few at a time"
        )]
        let notches = (
            (self.scroll.0 / 120.0).trunc() as i32,
            (self.scroll.1 / 120.0).trunc() as i32,
        );
        self.scroll.0 -= f64::from(notches.0) * 120.0;
        self.scroll.1 -= f64::from(notches.1) * 120.0;
        self.x.wheel(true, notches.0)?;
        self.x.wheel(false, notches.1)
    }

    /// Toggles lock keys until they match the controlling machine's.
    fn match_locks(&mut self, wanted: Locks) -> Result<()> {
        let current = self.x.locks()?;
        for (wanted, current, key) in [
            (wanted.caps, current.caps, HidUsage::CAPS_LOCK),
            (wanted.num, current.num, HidUsage::NUM_LOCK),
            (wanted.scroll, current.scroll, HidUsage::SCROLL_LOCK),
        ] {
            if wanted != current {
                self.x.key(key, true)?;
                self.x.key(key, false)?;
            }
        }
        Ok(())
    }
}

/// A hotkey as X grabs it: its last key that is not a modifier, and the modifiers held with
/// it.
fn x11_hotkey(chord: &[mkc_proto::HidUsage]) -> (mkc_proto::HidUsage, u16) {
    use mkc_proto::HidUsage;
    let modifier = |key: HidUsage| match key {
        HidUsage::SHIFT_LEFT | HidUsage::SHIFT_RIGHT => Some(0x01),
        HidUsage::CONTROL_LEFT | HidUsage::CONTROL_RIGHT => Some(0x04),
        HidUsage::ALT_LEFT | HidUsage::ALT_RIGHT => Some(0x08),
        HidUsage::META_LEFT | HidUsage::META_RIGHT => Some(0x40),
        _ => None,
    };
    let key = chord
        .iter()
        .rev()
        .find(|key| modifier(**key).is_none())
        .or(chord.last())
        .copied()
        .unwrap_or(HidUsage::SCROLL_LOCK);
    let modifiers = chord
        .iter()
        .filter(|held| **held != key)
        .filter_map(|held| modifier(*held))
        .fold(0, |mask, bit| mask | bit);
    (key, modifiers)
}

/// The desktop's monitors, as this machine's `Hello` describes them.
fn described(desktop: &Desktop) -> Vec<Monitor> {
    desktop
        .monitors()
        .iter()
        .map(|rect| Monitor {
            x: rect.x,
            y: rect.y,
            width: u32::try_from(rect.width).unwrap_or(0),
            height: u32::try_from(rect.height).unwrap_or(0),
            scale: 1.0,
        })
        .collect()
}

#[expect(clippy::cast_possible_truncation, reason = "a pixel on the desktop")]
fn rounded((x, y): (f64, f64)) -> (i32, i32) {
    (x.round() as i32, y.round() as i32)
}

#[cfg(test)]
mod tests;
