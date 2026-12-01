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
use mkc_platform_windows::desktop::{self as input_desktop, InputDesktop};
use mkc_platform_windows::display;
use mkc_platform_windows::hook::{HookEvent, Hooks, Mode};
use mkc_platform_windows::inject::Injector;
use mkc_platform_windows::priority::{self, Urgency};
use mkc_platform_windows::state;
use mkc_proto::HidUsage;
use mkc_proto::message::{Locks, Monitor};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender, WeakUnboundedSender};
use tokio::sync::oneshot;

use super::{Command, Event, Options, Platform, coalesce};

/// A command that takes longer than this is reported, to find lag.
const SLOW_COMMAND: Duration = Duration::from_millis(30);
/// How often to look for a change of the input desktop.
const DESKTOP_POLL: Duration = Duration::from_millis(250);
/// How often to look for a change of the monitors, in desktop polls.
const MONITOR_POLLS: u32 = 4;

pub async fn start(options: &Options) -> Result<Platform> {
    display::use_physical_pixels();
    let (events, event_rx) = mpsc::unbounded_channel();
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready) = oneshot::channel();
    let (done_tx, done) = oneshot::channel();
    let capture = !options.receive_only;
    let weak = commands.downgrade();
    if let Err(err) = priority::prioritize_process() {
        let _ = events.send(Event::Problem(format!(
            "could not raise mkc's priority, so busy moments may add lag: {err}"
        )));
    }
    thread::Builder::new()
        .name("mkc-desktop".into())
        .spawn(move || {
            let _ = priority::prioritize_thread(Urgency::Input);
            match Backend::start(capture, events, weak) {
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
    let monitors = described();
    let weak = commands.downgrade();
    let follow = options.follow_desktop;
    thread::Builder::new()
        .name("mkc-desktop-watch".into())
        .spawn(move || watch_desktops(&weak, follow))
        .context("starting the desktop watcher")?;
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
    /// What the hooks do, kept to start them again on another desktop.
    mode: Mode,
    /// The input desktop this thread and the hooks moved to, once they follow it.
    input_desktop: Option<InputDesktop>,
    clipboard: ClipboardListener,
    injector: Injector,
    events: UnboundedSender<Event>,
    watched: Vec<Edge>,
    /// Whether another machine controls this one.
    receiving: bool,
    /// The monitors, read when a crossing begins rather than for every motion event.
    desktop: Option<Desktop>,
    /// The monitors as last reported, to notice a change.
    monitors: Vec<Monitor>,
    /// For the hooks' watcher, to end a capture the hooks may have lost track of.
    commands: WeakUnboundedSender<Command>,
    /// The hotkeys, kept to give hooks started anew on another desktop.
    hotkeys: Vec<Vec<HidUsage>>,
}

impl Backend {
    fn start(
        capture: bool,
        events: UnboundedSender<Event>,
        commands: WeakUnboundedSender<Command>,
    ) -> Result<Self> {
        let mode = Mode::Watch { edges: Vec::new() };
        let hooks = if capture {
            Some(start_hooks(mode.clone(), None, &events, &commands)?)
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
            mode,
            input_desktop: None,
            clipboard,
            injector: Injector::new(),
            events,
            watched: Vec::new(),
            receiving: false,
            desktop: None,
            monitors: described(),
            commands,
            hotkeys: Vec::new(),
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
        let _ = self.set_mode(Mode::Watch { edges: Vec::new() });
    }

    /// Changes what the hooks do, and remembers it.
    fn set_mode(&mut self, mode: Mode) -> Result<()> {
        self.mode = mode.clone();
        match &self.hooks {
            Some(hooks) => hooks.set_mode(mode),
            None => Ok(()),
        }
    }

    /// Moves this thread and the hooks to the desktop that receives input now, if it changed.
    /// A capture in progress ends: its user is looking at a prompt on this machine.
    fn follow_desktop(&mut self) -> Result<()> {
        let desktop = InputDesktop::open()?;
        let current = match &self.input_desktop {
            Some(current) => Some(current.name().to_owned()),
            None => input_desktop::thread_name(),
        };
        if current.as_deref() == Some(desktop.name()) {
            // The thread and the hooks are there already. A handle they use stays open: Windows
            // refuses to close a desktop handle a thread of this process is on.
            if self.input_desktop.is_none() {
                self.input_desktop = Some(desktop);
            }
            return Ok(());
        }
        // This thread injects input and places the cursor on its own desktop.
        desktop.attach()?;
        let capturing = matches!(self.mode, Mode::Remote { .. });
        if capturing {
            self.mode = Mode::Watch {
                edges: self.watched.clone(),
            };
        }
        if self.hooks.is_some() {
            // Hooks see only their own desktop's input; the old ones go before new ones start.
            self.hooks = None;
            self.hooks = Some(start_hooks(
                self.mode.clone(),
                Some(&desktop),
                &self.events,
                &self.commands,
            )?);
            if let Some(hooks) = &self.hooks {
                hooks.set_hotkeys(self.hotkeys.clone());
            }
        }
        let _ = self.events.send(Event::Problem(format!(
            "input moved to the {} desktop, and mkc with it",
            desktop.name()
        )));
        if capturing {
            let _ = self.events.send(Event::CaptureEnded);
        }
        self.input_desktop = Some(desktop);
        Ok(())
    }

    fn execute(&mut self, command: Command) -> Result<()> {
        match command {
            // The hooks watch whichever edges `Watch` names.
            Command::Edges(_) => {}
            Command::Watch(edges) => {
                self.watched.clone_from(&edges);
                if !self.receiving {
                    self.set_mode(Mode::Watch { edges })?;
                }
            }
            Command::Capture { .. } => {
                if self.hooks.is_some() {
                    let desktop = desktop()?;
                    let (x, y) = display::cursor();
                    let park = desktop.monitor_at((f64::from(x), f64::from(y))).center();
                    self.set_mode(Mode::Remote { park })?;
                }
            }
            Command::Uncapture { edge, fraction } => {
                self.set_mode(Mode::Watch {
                    edges: self.watched.clone(),
                })?;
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
                self.set_mode(Mode::Controlled)?;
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
                // The other machine's motion is in 96-DPI pixels: as far by eye here.
                let scale = display::scale_at((x, y));
                let (dx, dy) = (dx * scale, dy * scale);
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
                self.set_mode(Mode::Watch {
                    edges: self.watched.clone(),
                })?;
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
            Command::FollowDesktop => self.follow_desktop()?,
            Command::CheckMonitors => {
                let monitors = described();
                if monitors != self.monitors {
                    self.monitors.clone_from(&monitors);
                    self.desktop = None;
                    // Setting the mode again has the hooks read the monitors again.
                    self.set_mode(self.mode.clone())?;
                    let _ = self.events.send(Event::Monitors(monitors));
                }
            }
            Command::Hotkeys(specs) => {
                self.hotkeys = specs.into_iter().map(|spec| spec.keys).collect();
                match &self.hooks {
                    Some(hooks) => hooks.set_hotkeys(self.hotkeys.clone()),
                    None if !self.hotkeys.is_empty() => {
                        let _ = self.events.send(Event::Limitation(
                            "hotkeys do not work on a machine that only receives".into(),
                        ));
                    }
                    None => {}
                }
            }
            Command::LostInput => {
                if matches!(self.mode, Mode::Remote { .. }) {
                    self.set_mode(Mode::Watch {
                        edges: self.watched.clone(),
                    })?;
                    let _ = self.events.send(Event::CaptureEnded);
                }
            }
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

/// Starts the hooks in `mode`, on `desktop` or this process's own, with a thread passing on
/// what they report.
fn start_hooks(
    mode: Mode,
    desktop: Option<&InputDesktop>,
    events: &UnboundedSender<Event>,
    commands: &WeakUnboundedSender<Command>,
) -> Result<Hooks> {
    let (hooks, hook_events) =
        Hooks::start_on(mode, desktop.map(InputDesktop::raw)).context("installing the hooks")?;
    let forward = events.clone();
    let commands = commands.clone();
    thread::Builder::new()
        .name("mkc-hook-events".into())
        .spawn(move || forward_hook_events(&hook_events, &forward, &commands))
        .context("starting the hook event thread")?;
    Ok(hooks)
}

/// Watches what the backend cannot be told of, until the engine is gone: the monitors, and
/// the input desktop. With `follow`, the backend follows input to each desktop; without, as a
/// user's own mkc, it can only end a capture when input goes to the lock screen or an admin
/// prompt, where it cannot see the keys being released. The watcher holds the command channel
/// only weakly, so the backend still stops when the engine does.
fn watch_desktops(commands: &WeakUnboundedSender<Command>, follow: bool) {
    // The first look always asks: a machine at its sign-in screen starts on Winlogon.
    let mut last: Option<String> = None;
    let mut polls = 0u32;
    loop {
        let Some(sender) = commands.upgrade() else {
            return;
        };
        let name = input_desktop::input_name();
        if follow {
            if name.is_some() && name != last && sender.send(Command::FollowDesktop).is_err() {
                return;
            }
        } else if name.as_deref() != Some("Default")
            && last.as_deref() == Some("Default")
            && sender.send(Command::LostInput).is_err()
        {
            return;
        }
        if name.is_some() || !follow {
            last = name;
        }
        polls += 1;
        if polls.is_multiple_of(MONITOR_POLLS) && sender.send(Command::CheckMonitors).is_err() {
            return;
        }
        drop(sender);
        thread::sleep(DESKTOP_POLL);
    }
}

/// The monitors as they are now, as this machine's `Hello` describes them: in physical pixels,
/// with each one's scale.
fn described() -> Vec<Monitor> {
    display::monitors_scaled()
        .into_iter()
        .map(|(screen, scale)| {
            let rect = Rect::from(screen);
            Monitor {
                x: rect.x,
                y: rect.y,
                width: u32::try_from(rect.width).unwrap_or(0),
                height: u32::try_from(rect.height).unwrap_or(0),
                #[expect(clippy::cast_possible_truncation, reason = "a scale such as 1.5")]
                scale: scale as f32,
            }
        })
        .collect()
}

/// The monitors as they are now.
fn desktop() -> Result<Desktop> {
    Desktop::new(display::monitors().into_iter().map(Rect::from))
        .context("Windows reports no monitors")
}

fn forward_hook_events(
    hook_events: &Receiver<HookEvent>,
    events: &UnboundedSender<Event>,
    commands: &WeakUnboundedSender<Command>,
) {
    while let Ok(event) = hook_events.recv() {
        // Windows dropped the hooks for a while: key releases may have gone past them.
        if matches!(event, HookEvent::Reinstalled(_))
            && let Some(commands) = commands.upgrade()
        {
            let _ = commands.send(Command::LostInput);
        }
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
            HookEvent::Hotkey(index) => Event::Hotkey(index),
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
