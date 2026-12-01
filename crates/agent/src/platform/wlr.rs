//! The Linux desktop on wlroots compositors (Sway, Hyprland, niri, labwc, river, Wayfire),
//! through `mkc_platform_linux::wlr`.
//!
//! One thread holds the Wayland connection and carries out the engine's commands in order,
//! waking also when the compositor has events. While another machine controls this one, mkc
//! places the pointer by absolute position on the monitors, so it knows when it pushes past an
//! outer edge. The clipboard goes through wlr-data-control, lazy both ways.

use std::os::fd::{AsRawFd, RawFd};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mkc_core::input::{Held, InputEvent};
use mkc_core::layout::{Desktop, Edge, Travel};
use mkc_platform_linux::idle_watch::IdleWatch;
use mkc_platform_linux::wlr::{Wlr, WlrEvent};
use mkc_proto::message::Monitor;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use super::{Command, Event, Options, Platform, coalesce};

/// The compositor is read at least this often, in case a wake-up was missed.
const IDLE_READ: Duration = Duration::from_millis(100);
/// How far inside an edge a returning pointer lands: off the one-pixel strip, so it does not
/// cross straight back.
const RETURN_INSET: f64 = 3.0;
/// Input quieter than this counts as idle to the compositor, so input after it is noticed.
const QUIET_MS: u32 = 300;
/// Input this long after mkc last injected anything is this machine's own.
const LOCAL_GRACE: Duration = Duration::from_millis(400);

/// Starts the wlroots backend on the compositor `$WAYLAND_DISPLAY` names.
pub async fn start(options: &Options) -> Result<Platform> {
    start_on(options, None).await
}

/// Starts the wlroots backend on the Wayland display `display`, or `$WAYLAND_DISPLAY`'s.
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

/// The Wayland connection's socket, for tokio to wait on.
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
    let opened = Wlr::connect(display.as_deref()).and_then(|wlr| {
        let desktop = Desktop::new(wlr.monitors()).context("the compositor reports no monitors")?;
        // SAFETY: the connection owns the socket and outlives this registration, which the end
        // of `run` drops first.
        let socket =
            unsafe { AsyncFd::register_with_interest(Socket(wlr.fd()), Interest::READABLE) }
                .map_err(|err| anyhow::anyhow!("waiting on the Wayland connection: {err}"))?;
        Ok((wlr, desktop, socket))
    });
    let (wlr, desktop, socket) = match opened {
        Ok(opened) => opened,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let _ = ready.send(Ok(described(&desktop)));
    let idle = match IdleWatch::connect(display.as_deref(), QUIET_MS) {
        Ok(idle) => Some(idle),
        Err(err) => {
            let _ = events.send(Event::Limitation(format!(
                "touching this machine's own mouse does not take control back from another \
                 machine here ({err:#}); the release keys on that machine do"
            )));
            None
        }
    };
    if !wlr.has_clipboard() {
        let _ = events.send(Event::Limitation(
            "the clipboard is not shared: the compositor offers no wlr-data-control".into(),
        ));
    }
    let mut backend = Backend {
        wlr,
        desktop,
        events,
        capture,
        watched: Vec::new(),
        capturing: false,
        receiving: false,
        cursor: (0.0, 0.0),
        held: Held::default(),
        wheel: (0, 0),
        idle,
        injected_at: Instant::now(),
        local_reported: false,
    };
    let mut idle = tokio::time::interval(IDLE_READ);
    loop {
        backend.dispatch();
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
                    backend.dispatch();
                    guard.clear_ready();
                }
            }
            _ = idle.tick() => backend.check_local_input(),
        }
    }
    // The engine has gone: leave nothing pressed or captured.
    let _ = backend.execute(Command::ReleaseAll);
    let _ = backend.wlr.release();
    let _ = backend.wlr.watch(&backend.desktop, &[]);
    // Before the connection closes its socket.
    drop(socket);
    drop(backend);
}

struct Backend {
    wlr: Wlr,
    desktop: Desktop,
    events: UnboundedSender<Event>,
    capture: bool,
    watched: Vec<Edge>,
    capturing: bool,
    receiving: bool,
    cursor: (f64, f64),
    held: Held,
    /// Wheel motion not yet a whole notch, in 120ths.
    wheel: (i32, i32),
    /// The compositor's idleness, which reveals this machine's own input.
    idle: Option<IdleWatch>,
    /// When mkc last injected anything.
    injected_at: Instant,
    /// Whether this machine's own input has been reported since the crossing began.
    local_reported: bool,
}

impl Backend {
    fn problem(&self, problem: String) {
        let _ = self.events.send(Event::Problem(problem));
    }

    fn send(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn dispatch(&mut self) {
        match self.wlr.dispatch() {
            Ok(events) => {
                for event in events {
                    self.compositor(event);
                }
            }
            Err(err) => self.problem(format!("reading from the compositor: {err:#}")),
        }
    }

    fn compositor(&mut self, event: WlrEvent) {
        let input = match event {
            WlrEvent::Reached { edge, x, y } => {
                if self.watched.contains(&edge) && !self.capturing && !self.receiving {
                    self.send(Event::EdgeHit {
                        edge,
                        fraction: self.desktop.fraction_along(edge, (x, y)),
                        locks: None,
                    });
                }
                return;
            }
            WlrEvent::CaptureLost => {
                if self.capturing {
                    self.capturing = false;
                    let _ = self.wlr.release();
                    self.send(Event::CaptureEnded);
                }
                return;
            }
            WlrEvent::Motion { dx, dy } => InputEvent::PointerMotion { dx, dy },
            WlrEvent::Button { button, pressed } => InputEvent::Button { button, pressed },
            WlrEvent::Wheel { x120, y120 } => InputEvent::ScrollDiscrete { x120, y120 },
            WlrEvent::Scroll { dx, dy } => InputEvent::ScrollSmooth { dx, dy },
            WlrEvent::ScrollStop { x, y } => InputEvent::ScrollStop { x, y },
            WlrEvent::Key { key, pressed } => InputEvent::Key { key, pressed },
            WlrEvent::ClipboardChanged { token, formats } => {
                self.send(Event::ClipboardChanged { token, formats });
                return;
            }
            WlrEvent::ClipboardRead { read, data } => {
                self.send(Event::ClipboardRead { read, data });
                return;
            }
            WlrEvent::PasteWanted { paste, format } => {
                self.send(Event::PasteWanted { paste, format });
                return;
            }
            WlrEvent::OutputsChanged => {
                self.outputs_changed();
                return;
            }
        };
        if self.capturing {
            self.send(Event::Input(input));
        }
    }

    /// While another machine controls this one, reports input that resumed well after mkc's
    /// own last injection: the user took this machine's own mouse or keyboard.
    fn check_local_input(&mut self) {
        let Some(idle) = &mut self.idle else {
            return;
        };
        let resumed = match idle.resumed() {
            Ok(resumed) => resumed,
            Err(err) => {
                self.idle = None;
                self.problem(format!("lost the compositor's idleness reports: {err:#}"));
                return;
            }
        };
        if resumed
            && self.receiving
            && !self.local_reported
            && self.injected_at.elapsed() >= LOCAL_GRACE
        {
            self.local_reported = true;
            self.send(Event::LocalInput);
        }
    }

    /// Monitors changed: the edges, and their strips, move with them.
    fn outputs_changed(&mut self) {
        let Some(desktop) = Desktop::new(self.wlr.monitors()) else {
            return;
        };
        if desktop.monitors() == self.desktop.monitors() {
            return;
        }
        self.desktop = desktop;
        // Every strip goes, then the watched edges get strips along their new stretches.
        if self.capture
            && !self.capturing
            && let Err(err) = self
                .wlr
                .watch(&self.desktop, &[])
                .and_then(|()| self.wlr.watch(&self.desktop, &self.watched))
        {
            self.problem(format!("watching the new monitors' edges: {err:#}"));
        }
        self.send(Event::Monitors(described(&self.desktop)));
    }

    fn execute(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Watch(edges) => {
                self.watched.clone_from(&edges);
                if self.capture {
                    self.wlr.watch(&self.desktop, &edges)?;
                }
            }
            Command::Edges(_) | Command::Decline { .. } => {}
            Command::Capture { .. } => {
                if !self.capture {
                    return Ok(());
                }
                if let Err(err) = self.wlr.capture() {
                    self.send(Event::CaptureEnded);
                    return Err(err.context("capturing the pointer and keyboard"));
                }
                self.capturing = true;
            }
            Command::Uncapture { edge, fraction } => {
                self.capturing = false;
                self.wlr.release()?;
                let point = inside(self.desktop.point_on(edge, fraction), edge);
                self.wlr.place(&self.desktop, point)?;
            }
            Command::Enter {
                edge,
                fraction,
                keys,
                buttons,
                locks,
            } => {
                self.cursor = inside(self.desktop.point_on(edge, fraction), edge);
                self.wlr.place(&self.desktop, self.cursor)?;
                self.receiving = true;
                self.local_reported = false;
                self.injected_at = Instant::now();
                if let Some(locks) = locks {
                    self.wlr.set_locks(locks.caps, locks.num)?;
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
            Command::OfferClipboard(formats) => self.wlr.offer_clipboard(formats)?,
            Command::ReadClipboard {
                read,
                token,
                format,
                limit,
            } => {
                if self.wlr.has_clipboard() {
                    self.wlr.read_clipboard(read, token, &format, limit)?;
                } else {
                    self.send(Event::ClipboardRead {
                        read,
                        data: Err("the clipboard is not shared here".into()),
                    });
                }
            }
            Command::Paste { paste, data } => self.wlr.paste(paste, data),
            Command::Hotkeys(chords) => {
                if !chords.is_empty() {
                    self.send(Event::Limitation(
                        "this compositor gives apps no global shortcuts: bind keys to `mkc lock` \
                         or `mkc switch NAME` in its own configuration instead"
                            .into(),
                    ));
                }
            }
        }
        Ok(())
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        self.held.record(&event);
        self.injected_at = Instant::now();
        match event {
            InputEvent::PointerMotion { dx, dy } => {
                match self.desktop.travel(self.cursor, dx, dy) {
                    Travel::Moved(to) => {
                        self.cursor = to;
                        self.wlr.place(&self.desktop, to)?;
                    }
                    Travel::Exited { edge, at } => {
                        self.cursor = at;
                        self.wlr.place(&self.desktop, at)?;
                        self.send(Event::PointerExit {
                            edge,
                            fraction: self.desktop.fraction_along(edge, at),
                        });
                    }
                }
            }
            InputEvent::Button { button, pressed } => self.wlr.button(button, pressed)?,
            InputEvent::Key { key, pressed } => self.wlr.key(key, pressed)?,
            InputEvent::ScrollDiscrete { x120, y120 } => {
                // Whole notches go out as such; a high-resolution wheel's parts add up first.
                self.wheel.0 += x120;
                self.wheel.1 += y120;
                let notches = (self.wheel.0 / 120 * 120, self.wheel.1 / 120 * 120);
                self.wheel.0 -= notches.0;
                self.wheel.1 -= notches.1;
                if notches != (0, 0) {
                    self.wlr.wheel(notches.0, notches.1)?;
                }
            }
            InputEvent::ScrollSmooth { dx, dy } => self.wlr.scroll(dx, dy)?,
            InputEvent::ScrollStop { x, y } => self.wlr.scroll_stop(x, y)?,
        }
        Ok(())
    }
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

/// A point `RETURN_INSET` pixels inside `edge` from `point` on it.
fn inside((x, y): (i32, i32), edge: Edge) -> (f64, f64) {
    let (x, y) = (f64::from(x), f64::from(y));
    match edge {
        Edge::Left => (x + RETURN_INSET, y),
        Edge::Right => (x - RETURN_INSET, y),
        Edge::Top => (x, y + RETURN_INSET),
        Edge::Bottom => (x, y - RETURN_INSET),
    }
}

#[cfg(test)]
mod tests;
