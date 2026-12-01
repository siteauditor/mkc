//! The Windows desktop: low-level hooks capture input, `SendInput` injects it, and a clipboard
//! listener reports other apps' copies.
//!
//! One thread owns the hooks, the injector and the listener and carries out the engine's
//! commands in order. Two more turn hook events and clipboard changes into engine events.

use std::sync::mpsc::Receiver;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mkc_core::input::InputEvent;
use mkc_core::layout::{Desktop, Edge, Rect, Travel, step_inside};
use mkc_platform_windows::clipboard::{self, ClipboardListener, Notice};
use mkc_platform_windows::display;
use mkc_platform_windows::hook::{HookEvent, Hooks, Mode};
use mkc_platform_windows::inject::Injector;
use mkc_platform_windows::priority::{self, Urgency};
use mkc_platform_windows::state;
use mkc_proto::HidUsage;
use mkc_proto::message::{Locks, Monitor};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use super::{Command, Event, Options, Platform, coalesce};

/// A command that takes longer than this is reported, to find lag.
const SLOW_COMMAND: Duration = Duration::from_millis(30);

pub async fn start(options: &Options) -> Result<Platform> {
    display::use_physical_pixels();
    let (events, event_rx) = mpsc::unbounded_channel();
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready) = oneshot::channel();
    let (done_tx, done) = oneshot::channel();
    let capture = !options.receive_only;
    if let Err(err) = priority::prioritize_process() {
        let _ = events.send(Event::Problem(format!(
            "could not raise mkc's priority, so busy moments may add lag: {err}"
        )));
    }
    thread::Builder::new()
        .name("mkc-desktop".into())
        .spawn(move || {
            let _ = priority::prioritize_thread(Urgency::Input);
            match Backend::start(capture, events) {
                Ok(backend) => {
                    let _ = ready_tx.send(Ok(()));
                    backend.run(command_rx);
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                }
            }
            let _ = done_tx.send(());
        })
        .context("starting the desktop thread")?;
    ready.await.context("the desktop thread stopped")??;
    let monitors = display::monitors()
        .into_iter()
        .map(|screen| {
            let rect = Rect::from(screen);
            Monitor {
                x: rect.x,
                y: rect.y,
                width: u32::try_from(rect.width).unwrap_or(0),
                height: u32::try_from(rect.height).unwrap_or(0),
                scale: 1.0,
            }
        })
        .collect();
    Ok(Platform {
        commands,
        events: event_rx,
        monitors,
        done,
    })
}

struct Backend {
    /// Absent on a machine that only receives.
    hooks: Option<Hooks>,
    clipboard: ClipboardListener,
    injector: Injector,
    events: UnboundedSender<Event>,
    watched: Vec<Edge>,
    /// Whether another machine controls this one.
    receiving: bool,
    /// The monitors, read when a crossing begins rather than for every motion event.
    desktop: Option<Desktop>,
}

impl Backend {
    fn start(capture: bool, events: UnboundedSender<Event>) -> Result<Self> {
        let hooks = if capture {
            let (hooks, hook_events) =
                Hooks::start(Mode::Watch { edges: Vec::new() }).context("installing the hooks")?;
            let forward = events.clone();
            thread::Builder::new()
                .name("mkc-hook-events".into())
                .spawn(move || forward_hook_events(&hook_events, &forward))
                .context("starting the hook event thread")?;
            Some(hooks)
        } else {
            None
        };
        let (clipboard, notices) =
            ClipboardListener::start().context("listening to the clipboard")?;
        let forward = events.clone();
        thread::Builder::new()
            .name("mkc-clipboard-events".into())
            .spawn(move || forward_clipboard_notices(&notices, &forward))
            .context("starting the clipboard event thread")?;
        Ok(Self {
            hooks,
            clipboard,
            injector: Injector::new(),
            events,
            watched: Vec::new(),
            receiving: false,
            desktop: None,
        })
    }

    fn run(mut self, mut commands: UnboundedReceiver<Command>) {
        let mut next = commands.blocking_recv();
        while let Some(command) = next.take() {
            let command = coalesce(command, &mut commands, &mut next);
            let name = command.name();
            let started = Instant::now();
            if let Err(err) = self.execute(command) {
                let _ = self.events.send(Event::Problem(format!("{err:#}")));
            }
            let took = started.elapsed();
            if took > SLOW_COMMAND {
                let _ = self.events.send(Event::Problem(format!(
                    "slow desktop command: {name} took {} ms",
                    took.as_millis()
                )));
            }
            if next.is_none() {
                next = commands.blocking_recv();
            }
        }
        // The engine has gone: leave nothing pressed, captured or hidden.
        let _ = self.injector.release_all();
        if let Some(hooks) = &self.hooks {
            let _ = hooks.set_mode(Mode::Watch { edges: Vec::new() });
        }
    }

    fn execute(&mut self, command: Command) -> Result<()> {
        match command {
            // The hooks watch whichever edges `Watch` names.
            Command::Edges(_) => {}
            Command::Watch(edges) => {
                self.watched.clone_from(&edges);
                if let Some(hooks) = &self.hooks
                    && !self.receiving
                {
                    hooks.set_mode(Mode::Watch { edges })?;
                }
            }
            Command::Capture { .. } => {
                if let Some(hooks) = &self.hooks {
                    let desktop = desktop()?;
                    let (x, y) = display::cursor();
                    let park = desktop.monitor_at((f64::from(x), f64::from(y))).center();
                    hooks.set_mode(Mode::Remote { park })?;
                }
            }
            Command::Uncapture { edge, fraction } => {
                if let Some(hooks) = &self.hooks {
                    hooks.set_mode(Mode::Watch {
                        edges: self.watched.clone(),
                    })?;
                }
                let point = step_inside(desktop()?.point_on(edge, fraction), edge);
                display::warp_cursor(point).context("placing the cursor")?;
            }
            Command::Decline { .. } => {}
            Command::Enter {
                edge,
                fraction,
                keys,
                buttons,
                locks,
            } => {
                let desktop = desktop()?;
                let point = step_inside(desktop.point_on(edge, fraction), edge);
                self.desktop = Some(desktop);
                display::warp_cursor(point).context("placing the cursor")?;
                // From now on, this machine's own mouse takes control back.
                self.receiving = true;
                if let Some(hooks) = &self.hooks {
                    hooks.set_mode(Mode::Controlled)?;
                }
                if let Some(locks) = locks {
                    self.match_locks(locks)?;
                }
                for key in keys {
                    self.injector.send(InputEvent::Key { key, pressed: true })?;
                }
                for button in buttons {
                    self.injector.send(InputEvent::Button {
                        button,
                        pressed: true,
                    })?;
                }
            }
            Command::Inject(InputEvent::PointerMotion { dx, dy }) => {
                let desktop = match self.desktop.take() {
                    Some(desktop) => desktop,
                    None => desktop()?,
                };
                let (x, y) = display::cursor();
                let from = (f64::from(x), f64::from(y));
                match desktop.travel(from, dx, dy) {
                    Travel::Moved(_) => self.injector.send(InputEvent::PointerMotion { dx, dy })?,
                    Travel::Exited { edge, at } => {
                        self.injector.send(InputEvent::PointerMotion {
                            dx: at.0 - from.0,
                            dy: at.1 - from.1,
                        })?;
                        let _ = self.events.send(Event::PointerExit {
                            edge,
                            fraction: desktop.fraction_along(edge, at),
                        });
                    }
                }
                self.desktop = Some(desktop);
            }
            Command::Leave => {
                self.receiving = false;
                self.desktop = None;
                if let Some(hooks) = &self.hooks {
                    hooks.set_mode(Mode::Watch {
                        edges: self.watched.clone(),
                    })?;
                }
            }
            Command::Inject(event) => self.injector.send(event)?,
            Command::ReleaseAll => self.injector.release_all()?,
            Command::OfferClipboard(formats) => self.clipboard.offer(formats)?,
            Command::ReadClipboard {
                read,
                token,
                format,
                limit,
            } => {
                // Reading may wait for the app that copied, and converting an image takes a
                // moment: neither may hold up input.
                let events = self.events.clone();
                thread::Builder::new()
                    .name("mkc-clipboard-read".into())
                    .spawn(move || {
                        let data = u32::try_from(token)
                            .map_err(anyhow::Error::from)
                            .and_then(|sequence| clipboard::read(sequence, &format, limit))
                            .map_err(|err| format!("{err:#}"));
                        let _ = events.send(Event::ClipboardRead { read, data });
                    })
                    .context("starting a clipboard read")?;
            }
            Command::Paste { paste, data } => self.clipboard.paste(paste, data),
        }
        Ok(())
    }

    /// Toggles lock keys until they match the controlling machine's.
    fn match_locks(&mut self, wanted: Locks) -> Result<()> {
        let current = state::locks();
        for (wanted, current, key) in [
            (wanted.caps, current.caps, HidUsage::CAPS_LOCK),
            (wanted.num, current.num, HidUsage::NUM_LOCK),
            (wanted.scroll, current.scroll, HidUsage::SCROLL_LOCK),
        ] {
            if wanted != current {
                self.injector.send(InputEvent::Key { key, pressed: true })?;
                self.injector.send(InputEvent::Key {
                    key,
                    pressed: false,
                })?;
            }
        }
        Ok(())
    }
}

/// The monitors as they are now.
fn desktop() -> Result<Desktop> {
    Desktop::new(display::monitors().into_iter().map(Rect::from))
        .context("Windows reports no monitors")
}

fn forward_hook_events(hook_events: &Receiver<HookEvent>, events: &UnboundedSender<Event>) {
    while let Ok(event) = hook_events.recv() {
        let event = match event {
            HookEvent::Edge { edge, at } => {
                // Dragging something to an edge is not a request to cross it.
                if state::any_button_held() {
                    continue;
                }
                let Ok(desktop) = desktop() else {
                    continue;
                };
                Event::EdgeHit {
                    edge,
                    fraction: desktop.fraction_along(edge, (f64::from(at.0), f64::from(at.1))),
                    locks: Some(state::locks()),
                }
            }
            HookEvent::Input(input) => Event::Input(input),
            HookEvent::LocalInput => Event::LocalInput,
            HookEvent::Reinstalled(stall) => Event::Problem(format!(
                "Windows dropped the input hooks after a {} ms stall; mkc reinstalled them",
                stall.as_millis()
            )),
            HookEvent::UnmappedKey { .. } | HookEvent::FakeAltGrCtrl => continue,
        };
        if events.send(event).is_err() {
            break;
        }
    }
}

fn forward_clipboard_notices(notices: &Receiver<Notice>, events: &UnboundedSender<Event>) {
    while let Ok(notice) = notices.recv() {
        let event = match notice {
            Notice::Change(change) if change.own => continue,
            Notice::Change(change) => match change.unread {
                Some(reason) => {
                    Event::Problem(format!("could not look at a clipboard change: {reason}"))
                }
                None => Event::ClipboardChanged {
                    token: u64::from(change.sequence),
                    // Something marked secret is not offered.
                    formats: if change.sensitive {
                        Vec::new()
                    } else {
                        change.formats.into_iter().map(String::from).collect()
                    },
                },
            },
            Notice::Render { paste, format } => Event::PasteWanted {
                paste,
                format: format.to_owned(),
            },
            Notice::Problem(problem) => Event::Problem(problem),
        };
        if events.send(event).is_err() {
            break;
        }
    }
}
